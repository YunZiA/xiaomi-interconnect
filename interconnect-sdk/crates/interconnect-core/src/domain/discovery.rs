//! 不依赖 mDNS 或 BLE 实现的发现设备快照；发现地址及账号哈希不构成认证凭据。

use serde::{Serialize, Deserialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryProtocol {
    XiaomiLyraMdns,
    XiaomiBle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustState {
    /// mDNS 本身不包含任何对端信任本机设备的证明。
    Unknown,
    /// 已建立同账号且经过认证的 MessageCenter 路由。
    Authenticated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// 设备列表的兼容展示状态；连接任务及真实会话状态由 SDK ConnectionTask 查询。
pub enum ConnectionState {
    /// 仅通过发现介质观测到，尚未建立经认证的小米传输。
    NotConnected,
    /// 已具备经认证且授权剪贴板能力的 MessageCenter 路由。
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    /// Lyra mDNS 实例标签。可用作发现标识，但不可与经认证的完整小米设备 ID 混淆。
    pub device_id: String,
    /// 仅解析用于同账号候选过滤；短账号哈希绝不跨守护进程 IPC 边界，也不授予信任。
    #[serde(skip)]
    pub account_hash: Option<[u8; 2]>,
    pub device_name: String,
    pub name_source: String,
    /// mDNS 广播不暴露经校验的 Android 设备类型。
    pub device_type: String,
    #[serde(default)]
    pub model_name: String,
    #[serde(default)]
    pub market_name: String,
    pub ip_addresses: Vec<String>,
    pub hostname: String,
    /// Lyra 发现使用的 UDP SRV 端口，绝不可作为数据端点使用。
    pub discovery_port: u16,
    /// 从 TXT `AppData` 的 `wifi_lan1` 链路地址解码得到的动态 UDP/KCP 服务端端口。
    /// 在完成小米物理、逻辑与身份握手前，仅作为传输候选端点。
    pub kcp_port: Option<u16>,
    pub kcp_endpoint_source: Option<String>,
    pub service_type: String,
    pub service_fullname: String,
    pub protocol: DiscoveryProtocol,
    pub transport: String,
    pub medium_type: Option<u32>,
    pub wifi_channel: Option<u16>,
    pub advertised_at_ms: Option<i64>,
    pub observed_at_ms: i64,
    pub app_data_len: Option<usize>,
    /// 仅记录摘要；原始 AppData 可能包含用户可见的设备信息。
    pub app_data_sha256: Option<String>,
    pub trust_state: TrustState,
    pub connection_state: ConnectionState,
    pub sync_capable: bool,
}
