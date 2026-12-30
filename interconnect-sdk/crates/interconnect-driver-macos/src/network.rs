//! macOS 平台原生网络接口观察与用户发起的 Wi-Fi 关联，不解释 NetBus 介质或上层业务。

mod return_path;
pub use return_path::WifiReturnPath;

use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    macos_networksetup_join_args, macos_networksetup_output_error, parse_macos_wifi_device,
    LocalInterfaceInfo, NetworkInterfaceInfo, SsidCache, WifiJoinRequest,
};
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

/// 枚举可用的非回环 IPv4 接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `head` 为有效可写输出指针；`getifaddrs` 返回由 libc 分配的链表，函数返回前统一由 `freeifaddrs` 释放。
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut interfaces = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` 指向 `getifaddrs` 返回链表中的有效节点，且在 `freeifaddrs` 之前保持只读有效。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `entry.ifa_addr` 非空且指向有效 `sockaddr` 头部，读取 `sa_family` 字段安全。
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: 已确认地址族为 `AF_INET`，`entry.ifa_addr` 按 `sockaddr_in` 布局只读访问安全。
        let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let raw = u32::from_be(address.sin_addr.s_addr);
        let ipv4 = Ipv4Addr::from(raw);
        if ipv4.is_unspecified() || ipv4.is_loopback() {
            continue;
        }
        if entry.ifa_name.is_null() {
            continue;
        }
        // SAFETY: `entry.ifa_name` 非空且由 `getifaddrs` 保证为以 NUL 结尾的 C 字符串。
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
            // SAFETY: 当前接口地址族已确认为 `AF_INET`，非空 `ifa_netmask` 采用 `sockaddr_in` 布局。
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
    // SAFETY: `head` 为本次 `getifaddrs` 成功返回的链表头指针，且此后不再解引用任何节点。
    unsafe { libc::freeifaddrs(head) };
    Ok(interfaces)
}

/// 枚举所有原生接口名与点对点标记，包括尚无 IPv4 地址的接口。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `head` 为有效可写输出指针；`getifaddrs` 返回由 libc 分配的链表，函数返回前统一由 `freeifaddrs` 释放。
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut entries: BTreeMap<String, bool> = BTreeMap::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` 指向 `getifaddrs` 返回链表中的有效节点，在 `freeifaddrs` 前只读有效。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_name.is_null() {
            continue;
        }
        // SAFETY: `entry.ifa_name` 非空且由 `getifaddrs` 保证为以 NUL 结尾的 C 字符串。
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }
            .to_string_lossy()
            .into_owned();
        let point_to_point = (entry.ifa_flags as i32) & libc::IFF_POINTOPOINT != 0;
        entries
            .entry(name)
            .and_modify(|existing| *existing |= point_to_point)
            .or_insert(point_to_point);
    }
    // SAFETY: `head` 为本次 `getifaddrs` 成功返回的链表头指针，且此后不再解引用任何节点。
    unsafe { libc::freeifaddrs(head) };
    Ok(entries
        .into_iter()
        .map(|(name, point_to_point)| NetworkInterfaceInfo {
            name,
            point_to_point,
        })
        .collect())
}

/// 本机首选 Wi-Fi SSID 缓存（无系统变更推送订阅时使用 15 秒降级 TTL），避免 5 秒局域网刷新频繁触发 `CoreWLAN` 查询。
static SSID_CACHE: SsidCache = SsidCache::new(Duration::from_secs(60), Duration::from_secs(15));

/// 直接经由 `CoreWLAN` 查询当前首选 Wi-Fi 接口的 SSID，不经过缓存。
fn query_lan_ssid() -> Option<String> {
    crate::corewlan::with_default_interface(|iface| iface.ssid()).flatten()
}

/// 查询当前首选 Wi-Fi 接口的 SSID（走进程内 15 秒降级 TTL 缓存）；macOS 14+ 缺少定位权限、未连接 Wi-Fi 或读取失败时返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    SSID_CACHE.get(false, query_lan_ssid)
}

/// 主动失效首选 Wi-Fi SSID 缓存（用于关联、断开或恢复 Wi-Fi 后刷新视图）。
pub(crate) fn invalidate_ssid_cache() {
    SSID_CACHE.invalidate();
}

/// 失效缓存后立即实时查询当前首选 Wi-Fi 接口的 SSID，用于入组、回连等写路径前置核验。
pub(crate) fn preferred_lan_ssid_live() -> Option<String> {
    SSID_CACHE.invalidate();
    SSID_CACHE.get(false, query_lan_ssid)
}

/// 读取当前首选 Wi-Fi 接口的 BSD 名称（例如 `en0`），避免硬编码。
fn corewlan_wifi_interface_name() -> Option<String> {
    crate::corewlan::with_default_interface(|iface| iface.interface_name()).flatten()
}

/// 通过 CoreWLAN 扫描指定 SSID 并尝试关联。
/// 返回 `Ok(true)` 表示已关联成功，`Ok(false)` 表示未扫描到该 SSID，`Err` 表示 CoreWLAN 返回错误。
fn corewlan_try_associate(
    ssid: &str,
    password: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    crate::corewlan::with_default_interface(|iface| {
        let networks = iface.scan_for_networks(ssid, false)?;
        let Some(network) = networks.into_iter().next() else {
            return Ok(false);
        };
        if is_cancelled() {
            return Err("连接热点 Wi-Fi 已取消".into());
        }
        iface.associate(network, password)?;
        Ok(true)
    })
    .unwrap_or_else(|| Err("未检测到可用的 macOS Wi-Fi 接口".to_owned()))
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
    if preferred_lan_ssid_live().as_deref() == Some(ssid) {
        return Ok(());
    }
    let deadline = Instant::now() + request.timeout;
    let mut last_error;
    loop {
        if is_cancelled() {
            bail!("连接热点 Wi-Fi 已取消");
        }
        match corewlan_try_associate(ssid, &request.password, is_cancelled) {
            Ok(true) => {
                invalidate_ssid_cache();
                return Ok(());
            }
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
                            invalidate_ssid_cache();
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
