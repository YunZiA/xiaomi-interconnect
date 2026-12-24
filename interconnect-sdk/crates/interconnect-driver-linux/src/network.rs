//! 平台原生网络接口观察，不解释 NetBus 介质或业务。

use anyhow::{bail, Context};
use interconnect_core::driver_api::network::{
    linux_nmcli_connect_args, LocalInterfaceInfo, NetworkInterfaceInfo, WifiJoinRequest,
};
use std::net::Ipv4Addr;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// 枚举可用的非回环 IPv4 接口，不识别上层线路介质。
pub fn ipv4_interfaces() -> anyhow::Result<Vec<LocalInterfaceInfo>> {
    use std::ffi::CStr;
    use std::ptr;

    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // getifaddrs 返回由 libc 持有的链表；结束时调用一次 freeifaddrs。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut interfaces = Vec::new();
    let mut current = head;
    while !current.is_null() {
        // current 指向 getifaddrs 返回的链表。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_addr.is_null() {
            continue;
        }
        // sa_family 指明 ifa_addr 的地址类型。
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_INET {
            continue;
        }
        // 安全性：已验证地址族为 AF_INET，可按 sockaddr_in 读取。
        let address = unsafe { &*(entry.ifa_addr as *const libc::sockaddr_in) };
        let raw = u32::from_be(address.sin_addr.s_addr);
        if raw == 0 || raw == u32::from(Ipv4Addr::LOCALHOST) {
            continue;
        }
        let name = if entry.ifa_name.is_null() {
            continue;
        } else {
            // ifa_name 是以 NUL 结尾的 C 字符串。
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
            // ifa_netmask 使用 AF_INET 布局。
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
    // 释放 getifaddrs 返回的链表。
    unsafe { libc::freeifaddrs(head) };
    Ok(interfaces)
}
 
/// 枚举所有原生接口名和点对点标记，包括尚无 IPv4 地址的接口。
pub fn network_interfaces() -> anyhow::Result<Vec<NetworkInterfaceInfo>> {
    use std::{ffi::CStr, ptr};
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut entries = std::collections::BTreeMap::new();
    let mut current = head;
    while !current.is_null() {
        // 安全性：链表在 freeifaddrs 之前有效，名称由 libc 持有。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if !entry.ifa_name.is_null() {
            let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy().into_owned();
            let point_to_point = entry.ifa_flags & libc::IFF_POINTOPOINT as u32 != 0;
            entries.entry(name).and_modify(|old| *old |= point_to_point).or_insert(point_to_point);
        }
    }
    unsafe { libc::freeifaddrs(head) };
    Ok(entries.into_iter().map(|(name, point_to_point)| NetworkInterfaceInfo { name, point_to_point }).collect())
}

/// 当前 Wi-Fi SSID；探测失败或没有有效网络时返回 None。
pub fn preferred_lan_ssid() -> Option<String> {
    {
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let iface = entry.file_name();
                let iface_str = iface.to_string_lossy();
                if !entry.path().join("wireless").exists() {
                    continue;
                }
                if let Ok(output) = std::process::Command::new("iw")
                    .args(["dev", &iface_str, "link"])
                    .output()
                {
                    if output.status.success() {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        for line in stdout.lines() {
                            if let Some(ssid) = line.trim().strip_prefix("SSID:") {
                                let ssid = ssid.trim();
                                if !ssid.is_empty() {
                                    return Some(ssid.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Ok(output) = std::process::Command::new("nmcli")
            .env("LC_ALL", "C")
            .args(["-t", "-f", "active,ssid", "dev", "wifi"])
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    if let Some(ssid) = line.strip_prefix("yes:") {
                        let ssid = ssid.trim();
                        if !ssid.is_empty() {
                            return Some(ssid.to_string());
                        }
                    }
                }
            }
        }
    }
    None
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
    if preferred_lan_ssid().as_deref() == Some(ssid) {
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
