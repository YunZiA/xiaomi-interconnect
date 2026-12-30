//! 小米 NetBus 物理、逻辑协议的 Protobuf 结构与物理连接复用路由封装。
//!
//! 当前 HyperOS 版本在物理传输上使用四类已确认的载荷类型：
//!
//! * `TransDataType == 1`：包含单个 `PhysConnFrame` 的 `MiConnectFrame`（V0 分支）。
//!   建链初期通过请求/响应同步设备与网络信息，之后才可打开逻辑通道。
//! * `TransDataType == 2`：包含一个或多个 `LogiConnFrame` 的 `MiConnectFrame`。
//!   逻辑协议消息（请求、响应、确认、断开与同步信息）走此路径。
//! * `TransDataType == 4`（`payload`）：1 字节目标逻辑网络 ID 前缀，后接应用载荷。
//! * `TransDataType == 5`（`payload-v2`）：1 字节目标 ID + 1 字节加密标记，后接应用载荷。
//!   当前 MessageCenter 对端通告此格式，加密流量携带标记 `1`。
//!
//! 下述 protobuf 结构还原自小米原生 SDK 并与其解析/序列化路径交叉核对。
//! 解码器会严格校验物理/逻辑分支互斥、枚举与 oneof 判别值匹配，并拒绝正文结构
//! 尚未恢复的物理消息类型。仅解码物理同步响应本身并不构成认证结论，后续逻辑层
//! 与 DeviceAuth 阶段仍为必需。

use anyhow::{anyhow, bail, Context};
use prost::{Enumeration, Message, Oneof};
use rand::Rng;
use sha2::{Digest, Sha256};

/// 单个完整 protobuf `MiConnectFrame` 的安全长度上限。
pub const MAX_MICONNECT_FRAME_LEN: usize = 1024 * 1024;
/// 单个序列化后逻辑连接内部协议帧的安全长度上限。
pub const MAX_LOGI_CONN_INNER_FRAME_LEN: usize = 256 * 1024;
/// 请求/响应私有数据及同步凭据的安全长度上限。
pub const MAX_LOGI_CONN_PRIVATE_DATA_LEN: usize = 64 * 1024;
/// 单个 `MiConnectFrame` 中允许携带的逻辑帧数量上限。
pub const MAX_LOGI_CONN_FRAMES: usize = 64;
/// 单个物理同步帧中允许携带的网络记录数量上限。
pub const MAX_PHYS_CONN_NETWORK_INFOS: usize = 64;
/// 物理连接标识与显示字符串的安全长度上限。
pub const MAX_PHYS_CONN_STRING_LEN: usize = 4096;
/// 同账号路径的 SyncInfo 携带完整的 32 字节 SHA-256 UID 哈希（而非发现阶段截断哈希）。
pub const SYNC_INFO_UID_HASH_LEN: usize = 32;
/// 原生 `AccountModule::GetUidFeature` 生成的随机挑战字节数。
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
/// 用于 protobuf 物理协议帧的原生 `TransDataType`。
pub const TRANS_DATA_TYPE_PHYSICAL_PROTOCOL: u8 = 1;
/// 用于 protobuf 逻辑协议帧的原生 `TransDataType`。
pub const TRANS_DATA_TYPE_LOGICAL_PROTOCOL: u8 = 2;
/// 原生 `TransDataType::payload`，用于原始已连接物理复用载荷封套。
pub const TRANS_DATA_TYPE_LOGICAL_PAYLOAD: u8 = 4;
/// 原生 `TransDataType::payload-v2`；相比类型 4，额外携带 1 字节标记用户载荷是否加密。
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
    // 小米后续新增此帧，保留了枚举值 8 与 oneof tag 10。
    UpdateNetworkInfo = 8,
}

/// 物理连接协议封套。
///
/// 在设备信息同步阶段，发送方在 `phys_conn_id` 中填入各自本地分配的物理连接 ID，
/// 因此两端 ID 彼此独立，需分别保留。原生心跳帧将此外层字段留零，并在正文中
/// 携带路由连接 ID；这两个值均不是 KCP 会话 ID（固定为 `0x12345678`）。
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

/// HyperOS 在物理路由建立后发送的信息更新帧。
/// HyperOS 4 会在更新正文中保留完整设备描述符与传输层专有扩展字段；两者均予保留，
/// 避免合法更新在严格校验时误判为协议错误。
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnUpdateDeviceInfoFrame {
    #[prost(message, optional, tag = "2")]
    pub device_info: Option<DeviceInfo>,
    #[prost(bytes = "vec", tag = "3")]
    pub field3_unknown: Vec<u8>,
}

/// 仅含 tag 的占位结构，用于识别尚不支持的 oneof 分支。
/// 严格校验始终拒绝此类分支。
#[derive(Clone, PartialEq, Message)]
pub struct UnsupportedPhysConnFrameBody {}

/// 原生物理断开请求。小米 `DisconnectBean` 仅包含单个时间戳，请求与响应均复用 uint64 tag 1。
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnDisconnectionRequestFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
}

/// 原生物理断开响应。接收端通过同一单字段 `DisconnectBean` 结构原样回显请求时间戳。
#[derive(Clone, PartialEq, Message)]
pub struct PhysConnDisconnectionResponseFrame {
    #[prost(uint64, tag = "1")]
    pub timestamp_ms: u64,
}

/// 原生物理心跳请求。字段布局与响应共享，还原自 protobuf 序列化器及 `KeepAliveBean`
/// 转换代码。常规请求填写 `timestamp_ms` 与 `heartbeat_flags`，其余字段为可选心跳元数据。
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

/// 原生物理心跳响应。`echo_timestamp_ms` 复制自请求的 `timestamp_ms`，供发起端计算 RTT；
/// `heartbeat_flags` 与可选第四字段亦原样回显。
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
    /// 原生 protobuf 以定长/长度分隔 string 存储；因传输私有数据不保证为有效 UTF-8，建模为字节数组。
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
    /// 原生物理连接结果码；`0` 表示对端接受设备信息交换。
    /// 注意：请求帧 tag 5 为 `request_medium_group`，两消息复用同一字段号但语义不同。
    #[prost(uint32, tag = "5")]
    pub result_code: u32,
    #[prost(message, repeated, tag = "6")]
    pub network_infos: Vec<NetworkInfo>,
    /// HyperOS 4 在拒绝物理路由时通过响应 tag 7 携带传输层状态元数据；予以保留以保持结构完整。
    #[prost(bytes = "vec", tag = "7")]
    pub field7_unknown: Vec<u8>,
}

/// 物理同步交换中通告的设备身份信息。
///
/// 原生 SDK 固定写入默认值的部分字段沿用保守占位命名，但其 protobuf 字段号与线型已逐字节确认。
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
    /// 较新小米终端上观测到的长度分隔原生扩展字段（lite 描述符中已剥离公开语义名）。
    #[prost(bytes = "vec", optional, tag = "11")]
    pub field11_unknown: Option<Vec<u8>>,
    /// 与 tag 11 并存的第二个长度分隔原生扩展字段。
    #[prost(bytes = "vec", optional, tag = "12")]
    pub field12_unknown: Option<Vec<u8>>,
    /// HyperOS 4 在物理设备描述符中新增通告的局域网介质类型；虽无公开字段名仍须保留。
    #[prost(uint32, tag = "13")]
    pub field13_unknown: u32,
    /// HyperOS 4 物理描述符在局域网介质字段之后附带的额外数值能力标志。
    #[prost(uint32, tag = "14")]
    pub field14_unknown: u32,
    /// HyperOS 4 在此扩展字段中发布设备短主机名。
    #[prost(string, tag = "15")]
    pub field15_unknown: String,
    /// HyperOS 4 在此扩展字段中发布芯片/机型标签。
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
    /// 对应小米原生 `IsNeedEncryptFrame`：对 `Request`/`Response`/`ResponseAck`/`Upgrade`
    /// 返回 `true`，对 `Disconnect`/`SyncInfo`/`AuthHandshake` 等其余帧返回 `false`。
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
    /// 是否允许本机创建 Wi-Fi Direct 网络。官方字段 2 使用缺省值 `false`。
    #[prost(bool, tag = "2")]
    pub can_be_server: bool,
    /// 是否允许本机加入对端创建的网络。官方字段 3 缺省为 `true`。
    /// `Option` 用来保留字段是否出现，读取时必须调用 [`Self::can_be_client_enabled`]。
    #[prost(bool, optional, tag = "3")]
    pub can_be_client: Option<bool>,
    #[prost(uint32, tag = "4")]
    pub role_select_type: u32,
    #[prost(message, optional, tag = "5")]
    pub p2p_role_pair: Option<LogiConnQueryP2pRolePairFrame>,
}

impl LogiConnServerQueryFrame {
    /// 按官方 SDK 的 proto2 缺省规则读取客户端入组能力。
    pub fn can_be_client_enabled(&self) -> bool {
        self.can_be_client.unwrap_or(true)
    }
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
    /// 项目 issue #4 的手机端解码与 mi-hyperconnect-lite c7d1cafd 的 WifiGroupConfig 一致。
    #[prost(uint32, tag = "5")]
    pub channel: u32,
    /// 沿用社区互操作实验中的设备类型位置，字段 6 的完整语义仍待核对。
    #[prost(uint32, tag = "6")]
    pub device_type: u32,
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
    /// 原生 `SetConnRequestFrame` 始终将此字段设为 `true`（lite 描述符未保留公开语义名）。
    #[prost(bool, tag = "7")]
    pub field7_enabled: bool,
    #[prost(bytes = "vec", tag = "10")]
    pub options: Vec<u8>,
}

/// 作为请求私有数据携带的 MessageCenter 连接角色提示。
///
/// 小米原生 `ConnectionClassic::StartConnect` 在本端为 master 时省略私有数据；
/// 非手表从端则调用 `FrameCreator::CreateConfirmInfoFrame(0, 0)`，其 proto2 线编码为
/// `08 00 10 00`。字段是否出现具有协议语义，因此使用 `Option<u32>` 保留精确编码。
#[derive(Clone, PartialEq, Message)]
pub struct ConfirmInfoFrame {
    #[prost(uint32, optional, tag = "1")]
    pub field1_unknown: Option<u32>,
    #[prost(uint32, optional, tag = "2")]
    pub field2_unknown: Option<u32>,
}

impl ConfirmInfoFrame {
    /// 本端作为非手表从端时发送的原生默认确认数据；master 端完全省略请求私有数据。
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
    /// 原生 `SetConnResponseFrame` 始终将该字段设为 `true`。
    #[prost(bool, tag = "3")]
    pub field3_enabled: bool,
    #[prost(message, optional, tag = "4")]
    pub tunnel_capacity: Option<TunnelCapacity>,
    #[prost(string, tag = "8")]
    pub description: String,
}

/// 接受连接对端返回的 TCP 隧道能力声明。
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

/// 最终响应确认帧（ResponseAck）中携带的选项。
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
    /// 小米 `SyncInfo` tag 8 携带的引导字节。
    ///
    /// 语义由传统 D2D 字段共同决定：当 `device_key` 与 `encrypted_cred` 均缺失时，
    /// 此处可携带明文规范编码的 DeviceAuth `AuthHandshake`；当二者存在时，当前
    /// HyperOS 在此处放入经 D2D 加密的 `Request` 内部帧以支持快速连接。原生 SDK
    /// 已剥离该字段的公开名称，仅对首次建链形态调用 [`decode_sync_info_embedded_frame`]。
    #[prost(bytes = "vec", tag = "8")]
    pub field8_unknown: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct UidFeatureInfo {
    /// 每次逻辑连接生成的 8 字节随机挑战。
    #[prost(bytes = "vec", tag = "1")]
    pub field1_unknown: Vec<u8>,
    /// `SHA256(challenge || SHA256(raw Xiaomi account UID))`。
    #[prost(bytes = "vec", tag = "2")]
    pub uid_hash: Vec<u8>,
}

impl UidFeatureInfo {
    /// 构造与原生 `AccountModule::GetUidFeature` 完全一致的首次建链 `SyncInfo` 账号特征。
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

    /// 校验观测到的 UID 特征，不向日志暴露原始账号 ID 或摘要。
    /// 此处仅为路由提示，AccountPair 证书仍为最终认证依据。
    pub fn matches_account_uid(&self, account_uid: &str) -> bool {
        let Ok(challenge) = self.field1_unknown.as_slice().try_into() else {
            return false;
        };
        Self::for_account_uid_with_challenge(account_uid, challenge)
            .is_ok_and(|expected| expected.uid_hash == self.uid_hash)
    }
}

/// 非加密逻辑协议帧中携带的 DeviceAuth 握手字节。
///
/// `data` 本身归属小米 DeviceAuth 握手并受该协议保护；`key_index` 标识发送方生成的
/// D2D 密钥槽位，对端须在把 `data` 交给 DeviceAuth 前将其记为自身的 `their_index`。
#[derive(Clone, PartialEq, Message)]
pub struct AuthHandshakeFrame {
    #[prost(uint32, tag = "1")]
    pub key_index: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

/// 构造物理连接发起方发送的首条 KCP 消息：规范编码的 type-1 物理设备信息同步请求。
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

/// 构造规范编码的 type-1 物理设备信息同步响应。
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

/// 构造原生物理心跳请求；小米在心跳流量中将外层 `PhysConnFrame.phys_conn_id` 置零。
pub fn build_miconnect_physical_keep_alive_request(
    request: PhysConnKeepAliveRequestFrame,
) -> anyhow::Result<Vec<u8>> {
    build_miconnect_physical_frame(
        0,
        PhysConnFrameType::KeepAliveRequest,
        phys_conn_frame::Frame::KeepAliveRequest(request),
    )
}

/// 构造心跳响应，按小米原生 `SendKeepAliveResponse` 路径原样回显请求字段。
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

/// 构造原生物理断开响应，按原生 `DisconnectBean` 转换路径原样回显请求时间戳。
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

/// 构造仅包含单个逻辑帧的 type-2 `MiConnectFrame`。
/// 建链期间 `local_id` 或 `remote_id` 可为零，但完整 `logi_conn_id` 必须已分配且非零。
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

/// 在执行全部安全性与语义校验后编码已构造的支持帧。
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

/// 解码并严格校验支持的 `MiConnectFrame`（拒绝混合分支、不匹配枚举/oneof 及未恢复正文的物理帧）。
pub fn decode_miconnect_frame(bytes: &[u8]) -> anyhow::Result<MiConnectFrame> {
    validate_blob("Xiaomi MiConnectFrame", bytes, MAX_MICONNECT_FRAME_LEN)?;
    let decoded = MiConnectFrame::decode(bytes).context("decode Xiaomi MiConnectFrame")?;
    validate_miconnect_frame(&decoded)?;
    Ok(decoded)
}

/// 构造并校验规范编码的逻辑协议内部帧。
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

/// 解码并严格校验支持的逻辑协议内部帧。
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

/// 解码可选的 `SyncInfo` tag 8 明文捎带 DeviceAuth 帧。
///
/// 当前小米手机端在首次建链时使用此形态：`device_key` 与 `encrypted_cred` 均为空，
/// tag 8 内为明文规范编码的 `AuthHandshake` 内部帧。快速连接时同一 tag 改放 D2D 加密的
/// `Request`，本辅助函数会在该场景刻意返回 `None`，确保密文在经对应密钥认证解密前
/// 不会被当作 protobuf 解析。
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

/// 构造 `Request` 内部帧，向调用方隐藏 protobuf 判别字段细节。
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

/// 序列化原生 `LogiConnDataDisposer::ToData` 用于 type-4 物理复用流量的 1 字节路由封套。
///
/// `destination_local_id` 为发送方保存的对端远端逻辑网络 ID；接收端将其解释为自身的 `local_id`。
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

/// 解码 type-4 物理复用路由字节并借用用户载荷切片。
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

/// 序列化小米原生 type-5（`payload-v2`）物理复用封套。
///
/// 原生 `LogiConnPhysReuse::SendPayloadByLogiConnId` 在前部写入远端逻辑网络 ID 与 1 字节
/// 加密标记；`DoLogiSendPayloadFrame` 提供 D2D 密文时标记为 `1`，仅明确允许明文的载荷为 `0`。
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

/// 解码小米 type-5（`payload-v2`）路由前缀与加密标记。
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
    // 未知/新传输的 `request_medium_group` 可为 0；Wi-Fi LAN 的当前原生映射为 0x100 -> 0x80。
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
    // 非零值在协议线上属于合法的对端错误响应；调用方须先检查 `result_code` 再判定物理连接就绪。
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
    // MessageCenter master 端省略请求 `private_data`，通用从端使用 4 字节规范 `ConfirmInfo`。
    // 按业务/角色区分的校验由上层请求验证执行。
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
    // 真实 HyperOS 互惠快连与子路由 SyncInfo 可能省略 timeout、trust_level 或 encrypted_cred；
    // 入站建链与回包方向的严格策略由会话层按角色与信任等级校验。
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
    if !has_device_key && has_encrypted_cred {
        bail!(
            "Xiaomi logical sync-info encrypted credential requires non-zero device key"
        );
    }
    if has_encrypted_cred {
        validate_private_data(
            "Xiaomi logical sync-info encrypted credential",
            &sync_info.encrypted_cred,
        )?;
    }

    let has_quick_bootstrap = has_device_key || has_encrypted_cred;
    if has_quick_bootstrap {
        // 原生 DoRequestQuickConnect 复用 tag 8 存放加密后的 Request 封套；此处刻意保持不透明，
        // 须由路由层解析 `device_key` 并完成认证解密后，再对明文调用 `decode_logi_conn_inner_frame`。
        if !sync_info.field8_unknown.is_empty() {
            validate_private_data(
                "Xiaomi logical sync-info encrypted quick-connect request",
                &sync_info.field8_unknown,
            )?;
        }
    } else {
        let _ = decode_sync_info_embedded_frame(sync_info)?;
    }
    // 接受方的对等 SyncInfo 可仅携带 UID 特征，既无首次建链引导也无快速连接引导。
    Ok(())
}

fn validate_auth_handshake(auth: &AuthHandshakeFrame) -> anyhow::Result<()> {
    // `DeviceKeyManager::GenerateKeyIndex` 递增进程内全局 u32 且回绕时显式跳过 0，
    // 因此 0 永不是合法的生成槽位索引。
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
