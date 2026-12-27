//! 主网络状态快照、路由信息与运行期网络异常分类。

use super::NetworkInterfaceId;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

/// 操作系统路由表中的默认路由摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteInfo {
    pub interface: NetworkInterfaceId,
    pub gateway: Option<IpAddr>,
    pub metric: u32,
}

/// 主网络的连通性状态分类。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectivityState {
    Online,
    LocalOnly,
    Disconnected,
    #[default]
    Unknown,
}

impl ConnectivityState {
    /// 返回供日志与诊断展示的小写状态标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::LocalOnly => "local_only",
            Self::Disconnected => "disconnected",
            Self::Unknown => "unknown",
        }
    }
}

/// 并发直连启动前与运行期采集的主网络基线快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryNetworkSnapshot {
    pub connected: bool,
    pub interface: NetworkInterfaceId,
    /// 当前主网卡的脱敏连接指纹（仅用于进程内比对用户是否手动换网，不落盘、不输出日志）。
    pub network_fingerprint: [u8; 32],
    pub local_addresses: Vec<IpAddr>,
    pub default_route: Option<RouteInfo>,
    pub frequency_mhz: Option<u32>,
    pub connectivity: ConnectivityState,
}

/// 运行期主网络保护守卫识别到的 7 类异常事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkAnomaly {
    /// 主 Wi-Fi 在非用户手动切网前提下意外断开。
    PrimaryWifiDisconnected,
    /// 系统默认路由出口被 P2P 虚拟接口抢占或原默认路由丢失。
    DefaultRouteHijacked,
    /// 原主网 IPv4 地址丢失且超过 DHCP 续租宽限期仍未恢复。
    PrimaryIpv4Lost,
    /// 主网或 KCP 队列时延/重传恶化，需压低互传带宽（不断开连接）。
    QualityDegraded,
    /// 无线网卡驱动重置或接口被移除。
    AdapterResetOrRemoved,
    /// 用户主动切换到了新的 Wi-Fi 网络（必须尊重，严禁强行抢回旧网）。
    UserSwitchedWifi,
    /// 用户在设置中切换至 `LanOnly` 或撤销了直连许可。
    PermissionRevoked,
}

impl NetworkAnomaly {
    /// 返回供日志与诊断输出的小写异常标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryWifiDisconnected => "primary_wifi_disconnected",
            Self::DefaultRouteHijacked => "default_route_hijacked",
            Self::PrimaryIpv4Lost => "primary_ipv4_lost",
            Self::QualityDegraded => "quality_degraded",
            Self::AdapterResetOrRemoved => "adapter_reset_or_removed",
            Self::UserSwitchedWifi => "user_switched_wifi",
            Self::PermissionRevoked => "permission_revoked",
        }
    }

    /// 该异常是否应把当前无线网卡驱动组合标记为 `Unstable` 熔断态。
    pub fn marks_adapter_unstable(self) -> bool {
        matches!(
            self,
            Self::PrimaryWifiDisconnected
                | Self::DefaultRouteHijacked
                | Self::PrimaryIpv4Lost
                | Self::AdapterResetOrRemoved
        )
    }
}

/// 驱动在建立或维护并发 P2P 虚拟接口期间直接观测到主网络受损时返回的结构化错误。
///
/// 即使驱动在返回错误前已自动清理临时虚拟接口、使系统默认路由恢复正常，
/// 上层 `P2pPolicy` 与自检引擎仍可通过 `downcast_ref::<P2pPrimaryNetworkError>()`
/// 提取准确异常类型，确保主网中断计数与 `Unstable` 熔断稳定生效。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pPrimaryNetworkError {
    pub anomaly: NetworkAnomaly,
    pub message: String,
}

impl P2pPrimaryNetworkError {
    /// 构造携带主网络异常分类的结构化错误。
    pub fn new(anomaly: NetworkAnomaly, message: impl Into<String>) -> Self {
        Self {
            anomaly,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for P2pPrimaryNetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for P2pPrimaryNetworkError {}
