//! 平台原生网络接口观察与个人热点 Wi-Fi 入网，不解释 NetBus 介质或业务。

mod ssid;

pub use ssid::preferred_lan_ssid;
pub(crate) use ssid::{connected_profile_for_adapter, invalidate_ssid_cache};

use crate::wlan_acm::{
    query_interface_state, should_retry_scan_miss, wait_cancellable, AcmFailureKind,
    AcmWaitOutcome, AcmWatcher, SCAN_MISS_RETRY_DELAY,
};
use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    windows_hotspot_profile_xml, LocalInterfaceInfo, NetworkInterfaceInfo, WifiJoinRequest,
    WifiSecurity,
};
use std::time::Instant;
use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_infrastructure, wlan_connection_mode_profile, wlan_interface_state_connected,
    WlanCloseHandle, WlanConnect, WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle,
    WlanSetProfile, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST, WLAN_PROFILE_USER,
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

struct WlanHandleGuard {
    handle: HANDLE,
}

impl WlanHandleGuard {
    fn open() -> anyhow::Result<Self> {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        // SAFETY: `negotiated` 与 `handle` 均为有效栈变量指针；成功返回的 WLAN 客户端句柄由 `WlanHandleGuard` 独占并在 `Drop` 中释放。
        let code = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        if code != ERROR_SUCCESS.0 {
            bail!("打开 Windows WLAN 句柄失败（code={code}）");
        }
        Ok(Self { handle })
    }

    fn first_interface_guid(&self) -> anyhow::Result<GUID> {
        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: `self.handle` 在守卫存活期内有效，`&mut list_ptr` 为有效输出指针；成功时由 `wlanapi` 分配内存并由下方 `WlanFreeMemory` 释放。
        let code = unsafe { WlanEnumInterfaces(self.handle, None, &mut list_ptr) };
        if code != ERROR_SUCCESS.0 || list_ptr.is_null() {
            bail!("枚举 Windows 无线网卡失败（code={code}）");
        }
        // SAFETY: 已确认 `WlanEnumInterfaces` 返回 `ERROR_SUCCESS` 且 `list_ptr` 非空，`list_ptr` 指向有效对齐的 `WLAN_INTERFACE_INFO_LIST`。
        let result = unsafe {
            let count = (*list_ptr).dwNumberOfItems as usize;
            if count == 0 {
                Err(anyhow::anyhow!("本机未检测到可用无线网卡"))
            } else {
                Ok((*list_ptr).InterfaceInfo[0].InterfaceGuid)
            }
        };
        // SAFETY: `list_ptr` 由本次 `WlanEnumInterfaces` 分配，此前所有引用已结束，此处仅释放一次。
        unsafe { WlanFreeMemory(list_ptr as *const _) };
        result
    }
}

impl Drop for WlanHandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.handle` 由 `WlanHandleGuard` 独占所有权且仅在 `Drop` 中关闭一次。
        let _ = unsafe { WlanCloseHandle(self.handle, None) };
    }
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
    if query_interface_state(guard.handle, &guid) == Some(wlan_interface_state_connected)
        && connected_profile_for_adapter(&guid).is_some_and(|profile| profile.ssid == ssid)
    {
        return Ok(());
    }

    let profile_name = ssid.to_owned();
    let set_profile_with = |sec: WifiSecurity| -> anyhow::Result<()> {
        let xml = windows_hotspot_profile_xml(&profile_name, ssid, &request.password, sec);
        let xml_wide = HSTRING::from(xml);
        let mut reason = 0u32;
        // SAFETY: `guard.handle`、`guid`、`xml_wide` 与 `&mut reason` 在同步调用期间均有效且存活。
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

    // 必须在 `WlanConnect` 前注册 ACM 监视器，且确保 `watcher` 在 `guard`（`WlanCloseHandle`）之前析构。
    let deadline = Instant::now() + request.timeout;
    let watcher = AcmWatcher::register(guard.handle, guid)?;

    let profile_wide = HSTRING::from(&profile_name);
    let params = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: wlan_connection_mode_profile,
        strProfile: PCWSTR(profile_wide.as_ptr()),
        pDot11Ssid: std::ptr::null_mut(),
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: dot11_BSS_type_infrastructure,
        dwFlags: 0,
    };

    loop {
        if is_cancelled() {
            bail!("连接热点 Wi-Fi 已取消");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("等待连接热点 Wi-Fi「{ssid}」超时，请在系统 Wi-Fi 列表中手动连接");
        }
        watcher.drain_pending();
        // SAFETY: `guard.handle`、`guid` 与 `params`（含指向 `profile_wide` 的 `PCWSTR`）在 `WlanConnect` 同步返回前均有效。
        let code = unsafe { WlanConnect(guard.handle, &guid, &params, None) };
        if code != ERROR_SUCCESS.0 {
            bail!("请求 Windows 连接热点 Wi-Fi 失败（code={code}）");
        }

        match watcher.wait_for_target(ssid, &profile_name, remaining, is_cancelled) {
            AcmWaitOutcome::Connected => {
                invalidate_ssid_cache();
                return Ok(());
            }
            AcmWaitOutcome::Stopped => bail!("连接热点 Wi-Fi 已取消"),
            AcmWaitOutcome::Failed { kind, reason_code } => {
                let left = deadline.saturating_duration_since(Instant::now());
                if should_retry_scan_miss(kind, left, SCAN_MISS_RETRY_DELAY) {
                    if !wait_cancellable(SCAN_MISS_RETRY_DELAY, is_cancelled) {
                        bail!("连接热点 Wi-Fi 已取消");
                    }
                    continue;
                }
                match kind {
                    AcmFailureKind::AuthFailed => {
                        bail!("连接热点 Wi-Fi「{ssid}」认证失败（reason={reason_code:?}），请检查热点密码或安全类型")
                    }
                    AcmFailureKind::ScanMiss => {
                        bail!("未发现热点 Wi-Fi「{ssid}」（reason={reason_code:?}），请确认手机热点已开启")
                    }
                    AcmFailureKind::ConnectTimeout | AcmFailureKind::Ignored => {
                        bail!("等待连接热点 Wi-Fi「{ssid}」超时（reason={reason_code:?}），请在系统 Wi-Fi 列表中手动连接")
                    }
                }
            }
        }
    }
}
