//! macOS 平台原生网络接口观察与用户发起的 Wi-Fi 关联，不解释 NetBus 介质或上层业务。

mod return_path;
pub use return_path::WifiReturnPath;

use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    macos_networksetup_join_args, macos_networksetup_output_error, parse_macos_wifi_device,
    LocalInterfaceInfo, NetworkInterfaceInfo, WifiJoinRequest,
};
use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};
use std::net::Ipv4Addr;
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

#[link(name = "CoreWLAN", kind = "framework")]
extern "C" {}

/// 枚举可用的非回环 IPv4 接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // 安全性：getifaddrs 返回由 libc 持有的链表，函数退出前统一通过 freeifaddrs 释放。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut interfaces = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // 安全性：current 指向 getifaddrs 返回链表中的有效节点。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // macOS 上 sa_family 为 u8，转换为 i32 后与 AF_INET 比较。
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // 安全性：已确认地址族为 AF_INET，可按 sockaddr_in 读取 IPv4 地址。
        let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let raw = u32::from_be(address.sin_addr.s_addr);
        let ipv4 = Ipv4Addr::from(raw);
        if ipv4.is_unspecified() || ipv4.is_loopback() {
            continue;
        }
        if entry.ifa_name.is_null() {
            continue;
        }
        // 安全性：ifa_name 为以 NUL 结尾的 C 字符串。
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let flags = entry.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        let netmask = if entry.ifa_netmask.is_null() {
            Ipv4Addr::UNSPECIFIED
        } else {
            // 安全性：IPv4 接口的 ifa_netmask 采用 sockaddr_in 布局。
            let mask = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in) };
            Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr))
        };
        interfaces.push(LocalInterfaceInfo {
            name,
            address: ipv4,
            netmask,
            running: flags & libc::IFF_RUNNING != 0,
            point_to_point: flags & libc::IFF_POINTOPOINT != 0,
        });
    }
    // 安全性：释放 getifaddrs 分配的整个链表。
    unsafe { libc::freeifaddrs(head) };
    Ok(interfaces)
}

/// 枚举所有原生接口名与点对点标记，包括尚无 IPv4 地址的接口。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // 安全性：getifaddrs 返回由 libc 持有的链表，函数退出前通过 freeifaddrs 释放。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut entries: BTreeMap<String, bool> = BTreeMap::new();
    let mut current = head;
    while !current.is_null() {
        // 安全性：链表在 freeifaddrs 前有效，接口名称由 libc 持有。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_name.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let point_to_point = (entry.ifa_flags as i32) & libc::IFF_POINTOPOINT != 0;
        entries
            .entry(name)
            .and_modify(|existing| *existing |= point_to_point)
            .or_insert(point_to_point);
    }
    unsafe { libc::freeifaddrs(head) };
    Ok(entries
        .into_iter()
        .map(|(name, point_to_point)| NetworkInterfaceInfo {
            name,
            point_to_point,
        })
        .collect())
}

/// 查询当前首选 Wi-Fi 接口的 SSID；macOS 14+ 缺少定位权限、未连接 Wi-Fi 或读取失败时返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CWWiFiClient")?;
        // 安全性：CoreWLAN 框架已链接，sharedWiFiClient/interface/ssid 均为标准只读选择器。
        let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
        if client.is_null() {
            return None;
        }
        let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
        if iface.is_null() {
            return None;
        }
        let ssid_obj: *mut AnyObject = unsafe { msg_send![iface, ssid] };
        if ssid_obj.is_null() {
            return None;
        }
        let utf8: *const c_char = unsafe { msg_send![ssid_obj, UTF8String] };
        if utf8.is_null() {
            return None;
        }
        let ssid = unsafe { CStr::from_ptr(utf8) }
            .to_string_lossy()
            .trim()
            .to_owned();
        (!ssid.is_empty()).then_some(ssid)
    })
}

fn nsstring_from_str(value: &str) -> Option<*mut AnyObject> {
    let cstr = CString::new(value).ok()?;
    let cls = AnyClass::get(c"NSString")?;
    // 安全性：在 autoreleasepool 内构造自动释放的 NSString，指针不逃逸当前调用。
    let obj: *mut AnyObject = unsafe { msg_send![cls, stringWithUTF8String: cstr.as_ptr()] };
    (!obj.is_null()).then_some(obj)
}

fn nserror_description(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "未知 CoreWLAN 错误".to_owned();
    }
    let desc: *mut AnyObject = unsafe { msg_send![err, localizedDescription] };
    if desc.is_null() {
        return "CoreWLAN 操作失败".to_owned();
    }
    let utf8: *const c_char = unsafe { msg_send![desc, UTF8String] };
    if utf8.is_null() {
        return "CoreWLAN 操作失败".to_owned();
    }
    unsafe { CStr::from_ptr(utf8) }
        .to_string_lossy()
        .trim()
        .to_owned()
}

/// 读取当前首选 Wi-Fi 接口的 BSD 名称（例如 `en0`），避免硬编码。
fn corewlan_wifi_interface_name() -> Option<String> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CWWiFiClient")?;
        let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
        if client.is_null() {
            return None;
        }
        let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
        if iface.is_null() {
            return None;
        }
        let name_obj: *mut AnyObject = unsafe { msg_send![iface, interfaceName] };
        if name_obj.is_null() {
            return None;
        }
        let utf8: *const c_char = unsafe { msg_send![name_obj, UTF8String] };
        if utf8.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(utf8) }
            .to_string_lossy()
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    })
}

/// 通过 CoreWLAN 扫描指定 SSID 并尝试关联。
/// 返回 `Ok(true)` 表示已关联成功，`Ok(false)` 表示未扫描到该 SSID，`Err` 表示 CoreWLAN 返回错误。
fn corewlan_try_associate(
    ssid: &str,
    password: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    autoreleasepool(|_| {
        let Some(cls) = AnyClass::get(c"CWWiFiClient") else {
            return Err("CoreWLAN 不可用".to_owned());
        };
        let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
        if client.is_null() {
            return Err("无法获取 CWWiFiClient".to_owned());
        }
        let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
        if iface.is_null() {
            return Err("未检测到可用的 macOS Wi-Fi 接口".to_owned());
        }
        let Some(ssid_ns) = nsstring_from_str(ssid) else {
            return Err("热点 SSID 包含非法空字符".to_owned());
        };
        let mut scan_err: *mut AnyObject = ptr::null_mut();
        // 安全性：scanForNetworksWithName:error: 返回自动释放的 NSSet<CWNetwork>。
        let networks: *mut AnyObject =
            unsafe { msg_send![iface, scanForNetworksWithName: ssid_ns, error: &mut scan_err] };
        if networks.is_null() {
            return if !scan_err.is_null() {
                Err(nserror_description(scan_err))
            } else {
                Ok(false)
            };
        }
        let network: *mut AnyObject = unsafe { msg_send![networks, anyObject] };
        if network.is_null() {
            return Ok(false);
        }
        let pwd_ns = if password.is_empty() {
            ptr::null_mut()
        } else {
            match nsstring_from_str(password) {
                Some(ns) => ns,
                None => return Err("热点密码包含非法空字符".to_owned()),
            }
        };
        let mut assoc_err: *mut AnyObject = ptr::null_mut();
        if is_cancelled() {
            return Err("连接热点 Wi-Fi 已取消".into());
        }
        // 安全性：CoreWLAN associateToNetwork:password:error: 返回 ObjC BOOL（objc2::runtime::Bool）。
        let ok: Bool = unsafe {
            msg_send![
                iface,
                associateToNetwork: network,
                password: pwd_ns,
                error: &mut assoc_err
            ]
        };
        if ok.as_bool() {
            Ok(true)
        } else {
            Err(nserror_description(assoc_err))
        }
    })
}

fn run_command_bounded(
    mut command: Command,
    timeout: Duration,
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<Output> {
    if is_cancelled() {
        bail!("连接热点 Wi-Fi 已取消");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 networksetup 失败")?;
    let deadline = Instant::now() + timeout;
    loop {
        if is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("连接热点 Wi-Fi 已取消");
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                return child
                    .wait_with_output()
                    .context("读取 networksetup 输出失败");
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).context("查询 networksetup 状态失败");
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("等待 networksetup 执行超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn resolve_wifi_bsd_device(is_cancelled: &(dyn Fn() -> bool + Send + Sync)) -> Option<String> {
    if let Some(name) = corewlan_wifi_interface_name() {
        return Some(name);
    }
    let mut cmd = Command::new("/usr/sbin/networksetup");
    cmd.arg("-listallhardwareports");
    let output = run_command_bounded(cmd, Duration::from_secs(3), is_cancelled).ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_macos_wifi_device(&stdout)
}

fn sleep_cancellable(duration: Duration, is_cancelled: &(dyn Fn() -> bool + Send + Sync)) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if is_cancelled() {
            return false;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        std::thread::sleep(step);
    }
    !is_cancelled()
}

/// 连接手机个人热点 Wi-Fi：优先 CoreWLAN 原生关联，必要时回退 `/usr/sbin/networksetup` 并在预算内等待热点广播就绪。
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
    if preferred_lan_ssid().as_deref() == Some(ssid) {
        return Ok(());
    }
    let deadline = Instant::now() + request.timeout;
    let mut last_error;
    loop {
        if is_cancelled() {
            bail!("连接热点 Wi-Fi 已取消");
        }
        match corewlan_try_associate(ssid, &request.password, is_cancelled) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                last_error = Some(format!("未扫描到热点 Wi-Fi「{ssid}」"));
            }
            Err(err) => {
                last_error = Some(err);
            }
        }
        if is_cancelled() {
            bail!("连接热点 Wi-Fi 已取消");
        }
        if let Some(device) = resolve_wifi_bsd_device(is_cancelled) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let mut cmd = Command::new("/usr/sbin/networksetup");
                cmd.args(macos_networksetup_join_args(&device, ssid, &request.password));
                match run_command_bounded(cmd, remaining.min(Duration::from_secs(8)), is_cancelled)
                {
                    Ok(output) => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        if let Some(err_msg) =
                            macos_networksetup_output_error(&stdout, &stderr, output.status.success())
                        {
                            last_error = Some(err_msg);
                        } else {
                            return Ok(());
                        }
                    }
                    Err(err) => {
                        if is_cancelled() {
                            return Err(err);
                        }
                        last_error = Some(err.to_string());
                    }
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= Duration::from_millis(500) {
            break;
        }
        if !sleep_cancellable(remaining.min(Duration::from_secs(2)), is_cancelled) {
            bail!("连接热点 Wi-Fi 已取消");
        }
    }
    let reason = last_error.unwrap_or_else(|| format!("未扫描到热点 Wi-Fi「{ssid}」"));
    bail!("自动连接热点 Wi-Fi「{ssid}」失败：{reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_interfaces_is_non_empty() {
        let interfaces = network_interfaces().expect("macOS getifaddrs 应成功");
        assert!(!interfaces.is_empty(), "应至少枚举到一个原生网络接口");
    }

    #[test]
    fn ipv4_interfaces_excludes_loopback_and_zero() {
        let interfaces = ipv4_interfaces().expect("macOS IPv4 接口枚举应成功");
        for iface in interfaces {
            assert!(!iface.address.is_loopback(), "不应包含回环地址");
            assert!(!iface.address.is_unspecified(), "不应包含 0.0.0.0");
            assert!(!iface.name.is_empty(), "接口名不应为空");
        }
    }

    #[test]
    fn preferred_lan_ssid_gracefully_handles_environment() {
        if let Some(ssid) = preferred_lan_ssid() {
            assert!(!ssid.trim().is_empty());
        }
    }
}
