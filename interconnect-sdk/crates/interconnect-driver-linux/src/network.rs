//! 平台原生网络接口观察，不解释 NetBus 介质或业务。

use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    linux_nmcli_active_wifi_args, linux_nmcli_connect_args, parse_linux_iw_link_ssid,
    parse_linux_nmcli_active_ssid, LocalInterfaceInfo, NetworkInterfaceInfo, SsidCache,
    WifiJoinRequest,
};
use std::net::Ipv4Addr;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// 缓存最近查询到的 Wi-Fi SSID，避免周期性 WLAN 刷新频繁 fork+exec `iw`/`nmcli`。
static SSID_CACHE: SsidCache = SsidCache::new(Duration::from_secs(30), Duration::from_secs(30));

/// 枚举可用的非回环 IPv4 接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    use std::ffi::CStr;
    use std::ptr;

    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `&mut head` 为有效可写指针；`libc::getifaddrs` 成功时分配由 libc 持有的链表，并在本函数末尾调用 `freeifaddrs` 释放。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut interfaces = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` 已判空，且指向 `getifaddrs` 返回的有效链表节点，在 `freeifaddrs(head)` 调用前只读有效。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: 已确认 `entry.ifa_addr` 非空，指向合法对齐的 `libc::sockaddr`，读取其首字段 `sa_family` 安全。
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // SAFETY: 已验证地址族为 `AF_INET`，`entry.ifa_addr` 实际布局为 `libc::sockaddr_in` 且在链表释放前有效。
        let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let raw = u32::from_be(address.sin_addr.s_addr);
        if raw == 0 || raw == u32::from(Ipv4Addr::LOCALHOST) {
            continue;
        }
        let name = if entry.ifa_name.is_null() {
            continue;
        } else {
            // SAFETY: 已确认 `entry.ifa_name` 非空，指向由 libc 持有的以 NUL 结尾的有效 C 字符串，在 `freeifaddrs` 前存活。
            unsafe { CStr::from_ptr(entry.ifa_name) }
                .to_string_lossy()
                .into_owned()
        };
        let flags = entry.ifa_flags as i32;
        if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
            continue;
        }
        let netmask = if entry.ifa_netmask.is_null() {
            Ipv4Addr::UNSPECIFIED
        } else {
            // SAFETY: 当前节点已确认为 `AF_INET` 且 `entry.ifa_netmask` 非空，按 `libc::sockaddr_in` 只读访问合法。
            let mask = unsafe { &*(entry.ifa_netmask as *const libc::sockaddr_in) };
            Ipv4Addr::from(u32::from_be(mask.sin_addr.s_addr))
        };
        interfaces.push(LocalInterfaceInfo {
            name,
            address: Ipv4Addr::from(raw),
            netmask,
            running: flags & libc::IFF_RUNNING != 0,
            point_to_point: flags & libc::IFF_POINTOPOINT != 0,
        });
    }
    // SAFETY: `head` 由本次成功的 `libc::getifaddrs` 分配，此前已停止解引用链表节点，此处仅释放一次。
    unsafe { libc::freeifaddrs(head) };
    Ok(interfaces)
}
 
/// 枚举所有原生接口名和点对点标记，包括尚无 IPv4 地址的接口。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    use std::{ffi::CStr, ptr};
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `&mut head` 为有效可写指针；`libc::getifaddrs` 成功时返回由 libc 持有的链表，在函数末尾释放。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut entries = std::collections::BTreeMap::new();
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` 已判空且指向 `getifaddrs` 返回的有效链表节点，在 `freeifaddrs(head)` 调用前存活。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if !entry.ifa_name.is_null() {
            // SAFETY: 已确认 `entry.ifa_name` 非空，指向由 libc 持有的以 NUL 结尾的有效 C 字符串。
            let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned();
            let point_to_point = entry.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0;
            entries.entry(name).and_modify(|old| *old |= point_to_point).or_insert(point_to_point);
        }
    }
    // SAFETY: `head` 由本次成功的 `libc::getifaddrs` 分配，所有借用已结束，此处仅释放一次。
    unsafe { libc::freeifaddrs(head) };
    Ok(entries.into_iter().map(|(name, point_to_point)| NetworkInterfaceInfo { name, point_to_point }).collect())
}

fn query_lan_ssid() -> Option<String> {
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let iface = entry.file_name();
            let iface_str = iface.to_string_lossy();
            if !entry.path().join("wireless").exists() {
                continue;
            }
            if let Ok(output) = Command::new("iw")
                .args(["dev", &iface_str, "link"])
                .output()
            {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    if let Some(ssid) = parse_linux_iw_link_ssid(&stdout) {
                        return Some(ssid);
                    }
                }
            }
        }
    }
    if let Ok(output) = Command::new("nmcli")
        .env("LC_ALL", "C")
        .args(linux_nmcli_active_wifi_args())
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(ssid) = parse_linux_nmcli_active_ssid(&stdout) {
                return Some(ssid);
            }
        }
    }
    None
}

/// 当前 Wi-Fi SSID；优先读取 30 秒回退缓存（未订阅系统切网推送），探测失败或没有有效网络时返回 `None`。
pub fn preferred_lan_ssid() -> Option<String> {
    SSID_CACHE.get(false, query_lan_ssid)
}

/// 主动失效本地 SSID 缓存，供切网、入组或恢复连接后立即刷新观察结果。
pub(crate) fn invalidate_ssid_cache() {
    SSID_CACHE.invalidate();
}

/// 失效缓存后实时查询当前 Wi-Fi SSID，避免切网前或状态核验时读到过期快照。
pub(crate) fn preferred_lan_ssid_live() -> Option<String> {
    SSID_CACHE.invalidate();
    SSID_CACHE.get(false, query_lan_ssid)
}

fn run_nmcli_bounded(
    args: &[String],
    timeout: Duration,
    is_cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> anyhow::Result<Output> {
    if is_cancelled() {
        bail!("连接热点 Wi-Fi 已取消");
    }
    let mut child = Command::new("nmcli")
        .env("LC_ALL", "C")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 nmcli 失败，请确认已安装 NetworkManager")?;
    let deadline = Instant::now() + timeout;
    loop {
        if is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("连接热点 Wi-Fi 已取消");
        }
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().context("读取 nmcli 输出失败"),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).context("查询 nmcli 状态失败");
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("等待 nmcli 连接热点 Wi-Fi 超时");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 通过 NetworkManager（`nmcli`）连接手机个人热点 Wi-Fi，并在热点刚启动尚未入表时自动重新扫描一次。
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
    let mut last_error = String::new();
    let mut rescanned = false;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait_secs = remaining.as_secs().clamp(1, 12);
        let args = linux_nmcli_connect_args(ssid, &request.password, wait_secs);
        let output = run_nmcli_bounded(&args, remaining.min(Duration::from_secs(14)), is_cancelled)?;
        if output.status.success() {
            invalidate_ssid_cache();
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        last_error = if !stderr.is_empty() { stderr } else { stdout };
        let lower = last_error.to_ascii_lowercase();
        let not_found = lower.contains("no network with ssid") || lower.contains("not found");
        if not_found && !rescanned {
            rescanned = true;
            let rescan_budget = deadline.saturating_duration_since(Instant::now());
            if rescan_budget > Duration::from_secs(2) {
                let rescan_args = vec!["device".to_owned(), "wifi".to_owned(), "rescan".to_owned()];
                let _ = run_nmcli_bounded(
                    &rescan_args,
                    rescan_budget.min(Duration::from_secs(4)),
                    is_cancelled,
                );
                let pause_until = Instant::now() + Duration::from_millis(1500);
                while Instant::now() < pause_until {
                    if is_cancelled() {
                        bail!("连接热点 Wi-Fi 已取消");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
        }
        break;
    }
    if last_error.is_empty() {
        bail!("自动连接热点 Wi-Fi「{ssid}」失败");
    }
    bail!("自动连接热点 Wi-Fi「{ssid}」失败：{last_error}")
}
