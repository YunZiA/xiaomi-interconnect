//! Windows 主网络快照采集与虚拟 GO 实际工作频率反查。
//!
//! 基于 `WlanEnumInterfaces`、无位置门控频率查询、WinRT `NetworkInformation`、
//! `GetAdaptersAddresses` 与 `GetBestRoute2` 采集主 STA 连接态、脱敏网络指纹、
//! 本地 IPv4、默认路由出口与当前中心频率，供 `NetworkProtectionGuard` 与 `virtual_go` 建组前后复核使用。

use super::native;
use crate::network::connected_profile_for_adapter;
use crate::wlan_acm::query_interface_state;
use interconnect_core::driver_api::wifi_p2p::{
    compute_network_fingerprint, ConnectivityState, NetworkAnomaly, NetworkInterfaceId,
    P2pPrimaryNetworkError, PrimaryNetworkSnapshot, RouteInfo,
};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Instant;
use windows::core::GUID;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceLuidToGuid, GetBestRoute2, MIB_IPFORWARD_ROW2,
};
use windows::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows::Win32::NetworkManagement::WiFi::{wlan_interface_state_connected, WlanCloseHandle};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKADDR_INET};

/// 采集当前主物理无线网卡的网络快照；无可用无线网卡或 WLAN 服务不可用时返回 `None`。
pub(super) fn snapshot_primary_network() -> Option<PrimaryNetworkSnapshot> {
    let started = Instant::now();
    let handle = native::open_handle().inspect_err(|_| {
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "主网快照：打开 WLAN 句柄失败"
        );
    }).ok()?;
    let snapshot = capture_primary_network_with_handle(handle);
    // SAFETY: `handle` 由本函数通过 `native::open_handle()` 打开并独占，所有查询已完成，此处仅关闭一次。
    let status = unsafe { WlanCloseHandle(handle, None) };
    if status != ERROR_SUCCESS.0 {
        tracing::warn!(status = status, "主网快照：关闭 WLAN 句柄失败");
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if snapshot.is_some() {
        tracing::debug!(elapsed_ms = elapsed_ms, "主网快照：采集完成");
    } else {
        tracing::debug!(elapsed_ms = elapsed_ms, "主网快照：未取得观测值");
    }
    snapshot
}

/// 持有网卡租约后，若锁前观测无法识别已连接的主网，重新采集以覆盖期间新建的连接。
pub(super) fn baseline_for_go(
    baseline: Option<&PrimaryNetworkSnapshot>,
    capture: impl FnOnce() -> Option<PrimaryNetworkSnapshot>,
) -> Option<PrimaryNetworkSnapshot> {
    baseline
        .filter(|item| item.connected && !item.interface.0.is_empty() && item.network_fingerprint != [0; 32])
        .cloned()
        .or_else(capture)
}

/// 在已打开的 `wlanapi` 句柄上采集主物理无线网卡快照。
fn capture_primary_network_with_handle(handle: HANDLE) -> Option<PrimaryNetworkSnapshot> {
    let started = Instant::now();
    let interfaces = native::enumerate_interfaces(handle);
    tracing::debug!(
        elapsed_ms = started.elapsed().as_millis() as u64,
        "主网快照：WLAN 接口枚举耗时"
    );
    let interfaces = interfaces.ok()?;
    // 优先选择当前已连接的真实物理无线网卡，其次回退到任一就绪物理无线网卡。
    let primary = interfaces
        .iter()
        .find(|iface| {
            iface.ready && iface.connected && !native::is_virtual_interface(&iface.description)
        })
        .or_else(|| {
            interfaces
                .iter()
                .find(|iface| iface.ready && !native::is_virtual_interface(&iface.description))
        })?;

    let interface_guid = native::guid_to_string(&primary.guid);
    let connected = query_interface_state(handle, &primary.guid)
        .map(|state| state == wlan_interface_state_connected)
        .unwrap_or(primary.connected);

    let local_addresses = primary_interface_ipv4s(&primary.guid);
    let default_route = query_default_ipv4_route();
    let network_token = if connected {
        let profile = connected_profile_for_adapter(&primary.guid);
        let gateway = default_route.as_ref().and_then(|route| route.gateway);
        build_network_token(
            profile.as_ref().map(|item| item.ssid.as_str()),
            gateway,
            &local_addresses,
        )
    } else {
        String::new()
    };
    let network_fingerprint = compute_network_fingerprint(&interface_guid, &network_token);

    let frequency_mhz = if connected {
        let started = Instant::now();
        let frequency = native::interface_frequency_mhz(handle, &primary.guid);
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "主网快照：工作频率查询耗时"
        );
        frequency
    } else {
        None
    };

    let connectivity = if !connected {
        ConnectivityState::Disconnected
    } else if default_route.is_some() && !local_addresses.is_empty() {
        ConnectivityState::Online
    } else if !local_addresses.is_empty() {
        ConnectivityState::LocalOnly
    } else {
        ConnectivityState::Unknown
    };

    Some(PrimaryNetworkSnapshot {
        connected,
        interface: NetworkInterfaceId(interface_guid),
        network_fingerprint,
        local_addresses,
        default_route,
        frequency_mhz,
        connectivity,
    })
}

/// 反查 Windows Wi-Fi Direct 虚拟 GO 接口的实际工作频率（MHz）。
///
/// 仅返回系统明确观测到的真实频率；未查到时必须返回 `None`，严禁伪填期望频率。
pub(super) fn hosted_virtual_go_frequency_mhz(guid: &GUID) -> Option<u32> {
    let handle = native::open_handle().ok()?;
    let frequency = native::interface_frequency_mhz(handle, guid);
    // SAFETY: `handle` 由本函数通过 `native::open_handle()` 打开并独占，所有查询已完成，此处仅关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    frequency
}

/// 基于无位置门控字段（SSID、默认网关与排序后的本地 IPv4）构造脱敏指纹输入令牌。
fn build_network_token(
    ssid: Option<&str>,
    gateway: Option<IpAddr>,
    local_addresses: &[IpAddr],
) -> String {
    let ssid = ssid.map(str::trim).filter(|value| !value.is_empty());
    let mut ipv4s: Vec<Ipv4Addr> = local_addresses
        .iter()
        .filter_map(|addr| match addr {
            IpAddr::V4(v4) => Some(*v4),
            IpAddr::V6(_) => None,
        })
        .collect();
    ipv4s.sort_unstable();
    ipv4s.dedup();
    if ssid.is_none() && gateway.is_none() && ipv4s.is_empty() {
        return String::new();
    }
    let ips = ipv4s
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let gw = gateway.map(|ip| ip.to_string()).unwrap_or_default();
    format!("{}|{}|{}", ssid.unwrap_or_default(), gw, ips)
}

/// 读取指定 WLAN 接口当前绑定的非回环 IPv4 地址列表。
fn primary_interface_ipv4s(guid: &GUID) -> Vec<IpAddr> {
    let Some(luid) = native::interface_luid_value(guid) else {
        return Vec::new();
    };
    let Ok(adapters) = native::adapter_addresses() else {
        return Vec::new();
    };
    adapters
        .into_iter()
        .filter(|adapter| adapter.interface_luid == luid)
        .flat_map(|adapter| adapter.ipv4.into_iter().map(IpAddr::V4))
        .collect()
}

/// 通过 `GetBestRoute2` 查询目标 `0.0.0.0` 的系统默认 IPv4 路由。
fn query_default_ipv4_route() -> Option<RouteInfo> {
    let mut dest = SOCKADDR_INET::default();
    dest.Ipv4 = SOCKADDR_IN {
        sin_family: AF_INET,
        ..Default::default()
    };
    let mut best_route = MIB_IPFORWARD_ROW2::default();
    let mut best_source = SOCKADDR_INET::default();
    // SAFETY: `dest`、`best_route` 与 `best_source` 均为已初始化的栈变量指针，同步调用不保留借用。
    let status = unsafe {
        GetBestRoute2(
            None,
            0,
            None,
            &dest,
            0,
            &mut best_route,
            &mut best_source,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let mut route_guid = GUID::zeroed();
    // SAFETY: `&best_route.InterfaceLuid` 与 `&mut route_guid` 均为有效已初始化栈变量指针。
    let converted = unsafe { ConvertInterfaceLuidToGuid(&best_route.InterfaceLuid, &mut route_guid) };
    let interface_id = if converted == ERROR_SUCCESS {
        native::guid_to_string(&route_guid)
    } else {
        // SAFETY: `NET_LUID_LH` 联合体中 `Value` 为 64 位整数视图，`GetBestRoute2` 已写入有效 LUID。
        let luid_val = unsafe { best_route.InterfaceLuid.Value };
        format!("luid:{luid_val}")
    };

    let gateway = extract_ipv4_from_sockaddr_inet(&best_route.NextHop)
        .filter(|ip| !ip.is_unspecified())
        .map(IpAddr::V4);

    Some(RouteInfo {
        interface: NetworkInterfaceId(interface_id),
        gateway,
        metric: best_route.Metric,
    })
}

/// 从 `SOCKADDR_INET` 联合体中提取 IPv4 地址；非 IPv4 族返回 `None`。
fn extract_ipv4_from_sockaddr_inet(addr: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    // SAFETY: `si_family` 为 `SOCKADDR_INET` 联合体所有变体的公共首字段，可直接读取地址族。
    let family = unsafe { addr.si_family };
    if family != AF_INET {
        return None;
    }
    // SAFETY: 已验证地址族为 `AF_INET`，按 `Ipv4` 变体读取 `S_addr` 合法。
    let raw = unsafe { addr.Ipv4.sin_addr.S_un.S_addr };
    Some(Ipv4Addr::from(raw.to_ne_bytes()))
}

/// 反查持有指定 IPv4 地址的网络适配器 GUID，供工作频率和主网路由复核共用。
pub(super) fn interface_guid_for_ipv4(ip: Ipv4Addr) -> Option<GUID> {
    let adapters = native::adapter_addresses().ok()?;
    let adapter = adapters
        .into_iter()
        .find(|adapter| adapter.ipv4.contains(&ip))?;
    let luid = NET_LUID_LH {
        Value: adapter.interface_luid,
    };
    let mut guid = GUID::zeroed();
    // SAFETY: `&luid` 与 `&mut guid` 均为有效已初始化栈变量指针。
    if unsafe { ConvertInterfaceLuidToGuid(&luid, &mut guid) } == ERROR_SUCCESS {
        Some(guid)
    } else {
        None
    }
}

/// 校验建组前后的主网络快照，确认主 Wi-Fi 未意外断开且默认路由未被虚拟网卡抢占。
pub(super) fn verify_primary_network_intact(
    before: Option<&PrimaryNetworkSnapshot>,
    after: Option<&PrimaryNetworkSnapshot>,
    virtual_interface_luid_guid: Option<&str>,
) -> Result<(), P2pPrimaryNetworkError> {
    let Some(before) = before else {
        return Ok(());
    };
    if !before.connected {
        return Ok(());
    }
    let Some(after) = after else {
        return Err(P2pPrimaryNetworkError::new(
            NetworkAnomaly::AdapterResetOrRemoved,
            "建组后无法观测主无线网卡状态，主网络可能已中断",
        ));
    };
    let user_switched_wifi = after.connected
        && before.network_fingerprint != [0u8; 32]
        && after.network_fingerprint != [0u8; 32]
        && after.network_fingerprint != before.network_fingerprint;
    if user_switched_wifi {
        return Ok(());
    }
    if !after.connected {
        return Err(P2pPrimaryNetworkError::new(
            NetworkAnomaly::PrimaryWifiDisconnected,
            "建组后主 Wi-Fi 意外断开，已立即停止虚拟 GO 保护主网络",
        ));
    }
    if let Some(before_route) = before.default_route.as_ref() {
        match after.default_route.as_ref() {
            None => {
                return Err(P2pPrimaryNetworkError::new(
                    NetworkAnomaly::DefaultRouteHijacked,
                    "建组后系统默认路由丢失，已立即停止虚拟 GO 保护主网络",
                ));
            }
            Some(after_route) => {
                let hijacked_by_virtual = virtual_interface_luid_guid.is_some_and(|virt_guid| {
                    !virt_guid.is_empty()
                        && after_route.interface.0.eq_ignore_ascii_case(virt_guid)
                        && !before_route.interface.0.eq_ignore_ascii_case(virt_guid)
                });
                let route_iface_changed =
                    !after_route.interface.0.eq_ignore_ascii_case(&before_route.interface.0);
                if hijacked_by_virtual || route_iface_changed {
                    return Err(P2pPrimaryNetworkError::new(
                        NetworkAnomaly::DefaultRouteHijacked,
                        "建组后系统默认路由被虚拟 GO 网卡抢占或偏离原出口，已立即停止虚拟 GO",
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(
        connected: bool,
        route_iface: Option<&str>,
    ) -> PrimaryNetworkSnapshot {
        PrimaryNetworkSnapshot {
            connected,
            interface: NetworkInterfaceId("primary-guid".to_owned()),
            network_fingerprint: [0x11; 32],
            local_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
            default_route: route_iface.map(|iface| RouteInfo {
                interface: NetworkInterfaceId(iface.to_owned()),
                gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                metric: 25,
            }),
            frequency_mhz: Some(5180),
            connectivity: if connected {
                ConnectivityState::Online
            } else {
                ConnectivityState::Disconnected
            },
        }
    }

    #[test]
    fn go_reuses_connected_baseline_and_refreshes_unusable_observations() {
        let online = sample_snapshot(true, Some("primary-guid"));
        let reused = baseline_for_go(Some(&online), || panic!("有效主网基线不应重复采集"));
        assert!(reused.unwrap().connected);

        let disconnected = sample_snapshot(false, None);
        let mut unknown = online.clone();
        unknown.network_fingerprint = [0; 32];
        for stale in [None, Some(&disconnected), Some(&unknown)] {
            let refreshed = baseline_for_go(stale, || Some(online.clone()));
            assert!(verify_primary_network_intact(
                refreshed.as_ref(),
                Some(&disconnected),
                None,
            ).is_err());
        }
    }

    #[test]
    fn build_network_token_is_deterministic_without_bssid() {
        let a = build_network_token(
            Some("示例主网"),
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            &[
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)),
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            ],
        );
        let b = build_network_token(
            Some("示例主网"),
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            &[
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)),
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
            ],
        );
        assert_eq!(a, b);
        assert_eq!(a, "示例主网|192.0.2.1|192.0.2.10,192.0.2.20");
        assert_eq!(build_network_token(None, None, &[]), "");
    }

    #[test]
    fn verify_primary_network_detects_disconnect_and_route_hijack() {
        let before = sample_snapshot(true, Some("primary-guid"));
        let intact = sample_snapshot(true, Some("primary-guid"));
        assert!(verify_primary_network_intact(
            Some(&before),
            Some(&intact),
            Some("virtual-guid")
        )
        .is_ok());

        let disconnected = sample_snapshot(false, Some("primary-guid"));
        assert!(verify_primary_network_intact(
            Some(&before),
            Some(&disconnected),
            Some("virtual-guid")
        )
        .is_err());

        let hijacked = sample_snapshot(true, Some("virtual-guid"));
        assert!(verify_primary_network_intact(
            Some(&before),
            Some(&hijacked),
            Some("virtual-guid")
        )
        .is_err());

        let route_lost = sample_snapshot(true, None);
        assert!(verify_primary_network_intact(
            Some(&before),
            Some(&route_lost),
            Some("virtual-guid")
        )
        .is_err());
    }
}
