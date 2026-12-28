//! Windows 主网络快照采集与虚拟 GO 实际工作频率反查。
//!
//! 基于 `WlanEnumInterfaces`、`WlanQueryInterface`、`GetAdaptersAddresses` 与 `GetBestRoute2`
//! 采集主 STA 连接态、脱敏网络指纹、本地 IPv4、默认路由出口与当前中心频率，
//! 供 `NetworkProtectionGuard` 与 `virtual_go` 建组前后复核使用。

use super::native;
use interconnect_core::driver_api::wifi_p2p::{
    compute_network_fingerprint, ConnectivityState, NetworkAnomaly, NetworkInterfaceId,
    P2pPrimaryNetworkError, PrimaryNetworkSnapshot, RouteInfo,
};
use std::net::{IpAddr, Ipv4Addr};
use windows::core::GUID;
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceLuidToGuid, GetBestRoute2, MIB_IPFORWARD_ROW2,
};
use windows::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_channel_number, WlanCloseHandle,
    WlanFreeMemory, WlanQueryInterface,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKADDR_INET};

/// 采集当前主物理无线网卡的网络快照；无可用无线网卡或 WLAN 服务不可用时返回 `None`。
pub(super) fn snapshot_primary_network() -> Option<PrimaryNetworkSnapshot> {
    let handle = native::open_handle().ok()?;
    let snapshot = capture_primary_network_with_handle(handle);
    // SAFETY: `handle` 由本函数通过 `native::open_handle()` 打开并独占，所有查询已完成，此处仅关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    snapshot
}

/// 在已打开的 `wlanapi` 句柄上采集主物理无线网卡快照。
fn capture_primary_network_with_handle(handle: HANDLE) -> Option<PrimaryNetworkSnapshot> {
    let interfaces = native::enumerate_interfaces(handle).ok()?;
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
    let current = native::current_state(handle, &primary.guid);
    let connected = current
        .as_ref()
        .map(|(state, _, _, _, _)| *state == wlan_interface_state_connected)
        .unwrap_or(primary.connected);

    let network_token = current
        .as_ref()
        .filter(|(state, _, _, _, _)| *state == wlan_interface_state_connected)
        .map(|(_, ssid, bssid, _, _)| {
            format!(
                "{ssid}|{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                bssid[0], bssid[1], bssid[2], bssid[3], bssid[4], bssid[5]
            )
        })
        .unwrap_or_default();

    let local_addresses = primary_interface_ipv4s(&primary.guid);
    let default_route = query_default_ipv4_route();
    let network_fingerprint = compute_network_fingerprint(&interface_guid, &network_token);

    let frequency_mhz = if connected {
        native::bss_frequency_mhz(handle, &primary.guid)
            .or_else(|| query_interface_channel_frequency_mhz(handle, &primary.guid))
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
    let frequency = native::bss_frequency_mhz(handle, guid)
        .or_else(|| query_interface_channel_frequency_mhz(handle, guid));
    // SAFETY: `handle` 由本函数通过 `native::open_handle()` 打开并独占，所有查询已完成，此处仅关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    frequency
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

/// 通过 `wlan_intf_opcode_channel_number` 读取接口当前信道号并转换为中心频率（MHz）。
fn query_interface_channel_frequency_mhz(handle: HANDLE, guid: &GUID) -> Option<u32> {
    let mut size = 0u32;
    let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在调用期间有效，`size` 与 `data` 为有效输出指针；非空 `data` 在下方释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            wlan_intf_opcode_channel_number,
            None,
            &mut size,
            &mut data,
            None,
        )
    };
    if code != ERROR_SUCCESS.0 || data.is_null() || size < 4 {
        if !data.is_null() {
            // SAFETY: `data` 由 `WlanQueryInterface` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(data) };
        }
        return None;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS`、`data` 非空且 `size >= 4`，该操作码返回 32 位信道号。
    let channel = unsafe { *(data as *const u32) };
    // SAFETY: `data` 由本次 `WlanQueryInterface` 分配，读取完成后仅释放一次。
    unsafe { WlanFreeMemory(data) };
    channel_number_to_frequency_mhz(channel)
}

/// 将 2.4 GHz / 5 GHz 常见 802.11 信道号换算为中心频率（MHz）；未知信道返回 `None`。
fn channel_number_to_frequency_mhz(channel: u32) -> Option<u32> {
    match channel {
        1..=13 => Some(2407 + channel * 5),
        14 => Some(2484),
        32..=177 => Some(5000 + channel * 5),
        _ => None,
    }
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
    fn channel_number_converts_24ghz_and_5ghz() {
        assert_eq!(channel_number_to_frequency_mhz(1), Some(2412));
        assert_eq!(channel_number_to_frequency_mhz(6), Some(2437));
        assert_eq!(channel_number_to_frequency_mhz(14), Some(2484));
        assert_eq!(channel_number_to_frequency_mhz(36), Some(5180));
        assert_eq!(channel_number_to_frequency_mhz(149), Some(5745));
        assert_eq!(channel_number_to_frequency_mhz(0), None);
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
