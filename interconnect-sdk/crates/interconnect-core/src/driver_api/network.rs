//! 通用网络接口观察数据；原生网卡枚举由平台驱动执行。

use std::net::Ipv4Addr;

/// 本地非回环 IPv4 网络接口的观察信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalInterfaceInfo {
    pub name: String,
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    /// 接口已运行，可用于挑选局域网端点。
    pub running: bool,
    pub point_to_point: bool,
}

/// 原生网络接口名称及点对点标记（含尚无 IPv4 地址的接口）。
#[derive(Clone)]
pub struct NetworkInterfaceInfo {
    pub name: String,
    pub point_to_point: bool,
}
