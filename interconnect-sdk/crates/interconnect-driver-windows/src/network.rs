//! 平台原生网络接口观察与个人热点 Wi-Fi 入网，不解释 NetBus 介质或业务。

use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    windows_hotspot_profile_xml, LocalInterfaceInfo, NetworkInterfaceInfo, WifiJoinRequest,
    WifiSecurity,
};
use std::time::{Duration, Instant};
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_infrastructure, wlan_connection_mode_profile, wlan_interface_state_connected,
    wlan_intf_opcode_current_connection, WlanCloseHandle, WlanConnect, WlanEnumInterfaces,
    WlanFreeMemory, WlanOpenHandle, WlanQueryInterface, WlanSetProfile,
    WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST,
    WLAN_PROFILE_USER,
};

/// 枚举本机可用的非回环、非链路本地 IPv4 网络接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    let addrs = if_addrs::get_if_addrs()?;
    let mut interfaces = Vec::new();
    for iface in addrs {
        if iface.is_loopback() {
            continue;
        }
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        let ip = v4.ip;
        if ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() {
            continue;
        }
        interfaces.push(LocalInterfaceInfo {
            name: iface.name,
            address: ip,
            netmask: v4.netmask,
            running: true,
            point_to_point: false,
        });
    }
    Ok(interfaces)
}

/// 枚举本机所有原生网络接口名（当前实现点对点标记恒为 `false`）。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    let entries: std::collections::BTreeSet<_> = if_addrs::get_if_addrs()?
        .into_iter()
        .map(|interface| interface.name)
        .collect();
    Ok(entries
        .into_iter()
        .map(|name| NetworkInterfaceInfo {
            name,
            point_to_point: false,
        })
        .collect())
}

/// 返回当前首选无线局域网 SSID；无活跃连接或查询失败时返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    let guard = WlanHandleGuard::open().ok()?;
    let guid = guard.first_interface_guid().ok()?;
    let (state, ssid) = current_connection_ssid(guard.handle, &guid)?;
    (state == wlan_interface_state_connected && !ssid.is_empty()).then_some(ssid)
}

struct WlanHandleGuard {
    handle: HANDLE,
}

impl WlanHandleGuard {
    fn open() -> anyhow::Result<Self> {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        // 安全性：输出参数为有效局部栈变量，成功返回的句柄在 Drop 中通过 WlanCloseHandle 释放。
        let code = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        if code != ERROR_SUCCESS.0 {
            bail!("打开 Windows WLAN 句柄失败（code={code}）");
        }
        Ok(Self { handle })
    }

    fn first_interface_guid(&self) -> anyhow::Result<GUID> {
        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // 安全性：list_ptr 由 WlanEnumInterfaces 分配，函数退出前通过 WlanFreeMemory 释放。
        let code = unsafe { WlanEnumInterfaces(self.handle, None, &mut list_ptr) };
        if code != ERROR_SUCCESS.0 || list_ptr.is_null() {
            bail!("枚举 Windows 无线网卡失败（code={code}）");
        }
        let result = unsafe {
            let count = (*list_ptr).dwNumberOfItems as usize;
            if count == 0 {
                Err(anyhow::anyhow!("本机未检测到可用无线网卡"))
            } else {
                Ok((*list_ptr).InterfaceInfo[0].InterfaceGuid)
            }
        };
        unsafe { WlanFreeMemory(list_ptr as *const _) };
        result
    }
}

impl Drop for WlanHandleGuard {
    fn drop(&mut self) {
        // 安全性：仅在有效句柄上调用一次关闭。
        let _ = unsafe { WlanCloseHandle(self.handle, None) };
    }
}

fn current_connection_ssid(
    handle: HANDLE,
    guid: &GUID,
) -> Option<(windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_STATE, String)> {
    let mut size = 0u32;
    let mut data_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    // 安全性：成功时 data_ptr 指向 WLAN_CONNECTION_ATTRIBUTES，读取后通过 WlanFreeMemory 释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            wlan_intf_opcode_current_connection,
            None,
            &mut size,
            &mut data_ptr,
            None,
        )
    };
    if code != ERROR_SUCCESS.0 || data_ptr.is_null() {
        return None;
    }
    let res = unsafe {
        let attrs = &*(data_ptr as *const WLAN_CONNECTION_ATTRIBUTES);
        let raw_ssid = &attrs.wlanAssociationAttributes.dot11Ssid;
        let len = (raw_ssid.uSSIDLength as usize).min(raw_ssid.ucSSID.len());
        let ssid = String::from_utf8_lossy(&raw_ssid.ucSSID[..len]).into_owned();
        (attrs.isState, ssid)
    };
    unsafe { WlanFreeMemory(data_ptr as *const _) };
    Some(res)
}

/// 通过 Windows `wlanapi.dll` 连接手机个人热点 Wi-Fi。
pub fn connect_wifi_network(
    request: &WifiJoinRequest,
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<()> {
    let ssid = request.ssid.trim();
    if ssid.is_empty() {
        bail!("热点 SSID 不能为空");
    }
    if is_cancelled() {
        bail!("连接热点 Wi-Fi 已取消");
    }
    let guard = WlanHandleGuard::open()?;
    let guid = guard.first_interface_guid()?;
    if let Some((state, current)) = current_connection_ssid(guard.handle, &guid) {
        if state == wlan_interface_state_connected && current == ssid {
            return Ok(());
        }
    }

    let profile_name = ssid.to_owned();
    let set_profile_with = |sec: WifiSecurity| -> anyhow::Result<()> {
        let xml = windows_hotspot_profile_xml(&profile_name, ssid, &request.password, sec);
        let xml_wide = HSTRING::from(xml);
        let mut reason = 0u32;
        // 安全性：handle 与 guid 均在守卫生命周期内有效。
        let code = unsafe {
            WlanSetProfile(
                guard.handle,
                &guid,
                WLAN_PROFILE_USER,
                &xml_wide,
                PCWSTR::null(),
                true,
                None,
                &mut reason,
            )
        };
        if code != ERROR_SUCCESS.0 {
            bail!("写入 Wi-Fi 配置失败（code={code}, reason={reason}）");
        }
        Ok(())
    };
    if let Err(err) = set_profile_with(request.security) {
        if request.security == WifiSecurity::Wpa3Sae {
            set_profile_with(WifiSecurity::Wpa2Psk).with_context(|| format!("{err}"))?;
        } else {
            return Err(err);
        }
    }

    let profile_wide = HSTRING::from(&profile_name);
    let params = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: wlan_connection_mode_profile,
        strProfile: PCWSTR(profile_wide.as_ptr()),
        pDot11Ssid: std::ptr::null_mut(),
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: dot11_BSS_type_infrastructure,
        dwFlags: 0,
    };
    // 安全性：params 引用当前栈上的 profile_wide，在 WlanConnect 返回前始终有效。
    let code = unsafe { WlanConnect(guard.handle, &guid, &params, None) };
    if code != ERROR_SUCCESS.0 {
        bail!("请求 Windows 连接热点 Wi-Fi 失败（code={code}）");
    }

    let deadline = Instant::now() + request.timeout;
    while Instant::now() < deadline {
        if is_cancelled() {
            bail!("连接热点 Wi-Fi 已取消");
        }
        if let Some((state, current)) = current_connection_ssid(guard.handle, &guid) {
            if state == wlan_interface_state_connected && current == ssid {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    bail!("等待连接热点 Wi-Fi「{ssid}」超时，请在系统 Wi-Fi 列表中手动连接")
}
