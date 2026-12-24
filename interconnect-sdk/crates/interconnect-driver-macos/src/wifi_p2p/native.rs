//! macOS `CoreWLAN` 临时热点关联与原网络恢复实现。
//!
//! 手机 Wi-Fi Direct Group Owner 以标准 WPA2-PSK 接入点形式工作，并在 `192.168.49.1` 提供 DHCP。
//! 优先通过 `CoreWLAN` 关联，不会将临时 `DIRECT-` 热点写入系统首选网络列表；仅在 `CoreWLAN`
//! 返回错误时回退 `/usr/sbin/networksetup`，并在释放守卫时主动删除临时首选网络、断开热点并恢复原 Wi-Fi。

use interconnect_core::driver_api::network::{
    macos_networksetup_join_args, macos_networksetup_output_error,
};
use interconnect_core::driver_api::wifi_p2p::{
    NetworkInterfaceId, P2pAssociation, P2pBackend, P2pCapabilities, P2pJoinConfig, P2pJoinError,
    P2pJoinGuard, P2pJoinResult, P2pSessionToken, P2pStatus, WifiConnectionState,
    WifiInterfaceInfo,
};
use interconnect_core::driver_api::StopToken;
use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::ffi::{c_char, CStr, CString};
use std::net::{IpAddr, Ipv4Addr};
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// 从开始到拿到 P2P 网段地址的总预算，需短于手机侧约 15 秒的 P2P 等待上限。
const JOIN_BUDGET: Duration = Duration::from_secs(14);
const CONNECT_BUDGET: Duration = Duration::from_secs(10);
const DHCP_BUDGET: Duration = Duration::from_secs(6);
const SCAN_RETRY_INTERVAL: Duration = Duration::from_millis(300);
const DHCP_POLL_INTERVAL: Duration = Duration::from_millis(150);
const RESTORE_GRACE_BUDGET: Duration = Duration::from_millis(1_200);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_WIFI_FREQ_MHZ: u32 = 2437;
const DEFAULT_P2P_GO_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);

fn join_error(result: P2pJoinResult, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(P2pJoinError::new(result, message))
}

fn nsstring_from_str(value: &str) -> Option<*mut AnyObject> {
    let cstr = CString::new(value).ok()?;
    let cls = AnyClass::get(c"NSString")?;
    // 安全性：在 autoreleasepool 内构造自动释放的 NSString，指针不逃逸当前调用。
    let obj: *mut AnyObject = unsafe { msg_send![cls, stringWithUTF8String: cstr.as_ptr()] };
    (!obj.is_null()).then_some(obj)
}

fn nsstring_to_string(obj: *mut AnyObject) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let utf8: *const c_char = unsafe { msg_send![obj, UTF8String] };
    if utf8.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(utf8) }
        .to_string_lossy()
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

fn nserror_description(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "未知 CoreWLAN 错误".to_owned();
    }
    let desc: *mut AnyObject = unsafe { msg_send![err, localizedDescription] };
    nsstring_to_string(desc).unwrap_or_else(|| "CoreWLAN 操作失败".to_owned())
}

fn corewlan_default_interface() -> Option<*mut AnyObject> {
    let cls = AnyClass::get(c"CWWiFiClient")?;
    let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
    if client.is_null() {
        return None;
    }
    let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
    (!iface.is_null()).then_some(iface)
}

/// 将 2.4/5 GHz 信道号换算为对应中心频率（MHz），未知信道回退默认 2437 MHz。
pub(super) fn wifi_channel_to_mhz(channel: isize) -> u32 {
    match channel {
        1..=13 => (2407 + channel * 5) as u32,
        14 => 2484,
        36..=177 => (5000 + channel * 5) as u32,
        _ => DEFAULT_WIFI_FREQ_MHZ,
    }
}

/// 将 6 字节硬件地址格式化为大写冒号分隔字符串；全零地址返回 `None`。
pub(super) fn format_mac_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.len() != 6 || bytes.iter().all(|&b| b == 0) {
        return None;
    }
    Some(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
    ))
}

fn normalize_mac_string(raw: &str) -> Option<String> {
    let parts: Vec<u8> = raw
        .trim()
        .split(':')
        .map(|part| u8::from_str_radix(part, 16).ok())
        .collect::<Option<Vec<_>>>()?;
    format_mac_bytes(&parts)
}

/// 通过 `getifaddrs` 的 `AF_LINK`（`sockaddr_dl`）读取指定接口的 6 字节 MAC，
/// 不受 macOS 14+ 定位权限遮蔽影响。
fn interface_link_mac(target_iface: &str) -> Option<String> {
    let mut head: *mut libc::ifaddrs = ptr::null_mut();
    // 安全性：getifaddrs 返回由 libc 分配的链表，函数返回前统一通过 freeifaddrs 释放。
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return None;
    }
    let mut result = None;
    let mut current = head;
    while !current.is_null() {
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_name.is_null() || entry.ifa_addr.is_null() {
            continue;
        }
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy();
        if name != target_iface {
            continue;
        }
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_LINK {
            continue;
        }
        // 安全性：已核对地址族为 AF_LINK；sockaddr_dl 实际长度由 sdl_len 给出，
        // 必须基于 sdl_data 偏移与 sdl_len 做边界校验后通过原始字节指针读取，禁止对定长字段切片越界访问。
        let sdl_ptr = entry.ifa_addr as *const libc::sockaddr_dl;
        let sdl = unsafe { &*sdl_ptr };
        let base_offset = std::mem::offset_of!(libc::sockaddr_dl, sdl_data);
        let nlen = usize::from(sdl.sdl_nlen);
        let alen = usize::from(sdl.sdl_alen);
        let total_len = usize::from(sdl.sdl_len);
        if alen == 6 && base_offset.saturating_add(nlen).saturating_add(alen) <= total_len {
            let mac_ptr = unsafe { (sdl_ptr as *const u8).add(base_offset + nlen) };
            let mac_slice = unsafe { std::slice::from_raw_parts(mac_ptr, 6) };
            if let Some(mac) = format_mac_bytes(mac_slice) {
                result = Some(mac);
                break;
            }
        }
    }
    unsafe { libc::freeifaddrs(head) };
    result
}

/// 判断接口上的 IPv4 是否为有效的手机 P2P GO 分配客户端地址（与 GO 同 `/24` 且不等于 GO 地址）。
pub(super) fn is_p2p_client_ipv4(ip: Ipv4Addr, peer_ipv4: Option<Ipv4Addr>) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return false;
    }
    let go_ip = peer_ipv4.unwrap_or(DEFAULT_P2P_GO_IP);
    if ip == go_ip {
        return false;
    }
    let octets = ip.octets();
    let go_octets = go_ip.octets();
    octets[0] == go_octets[0] && octets[1] == go_octets[1] && octets[2] == go_octets[2]
}

fn interface_ipv4s(iface_name: &str) -> Vec<Ipv4Addr> {
    crate::network::ipv4_interfaces()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.name == iface_name)
        .map(|entry| entry.address)
        .collect()
}

fn has_non_p2p_ipv4(iface_name: &str, peer_ipv4: Option<Ipv4Addr>) -> bool {
    interface_ipv4s(iface_name)
        .into_iter()
        .any(|ip| !is_p2p_client_ipv4(ip, peer_ipv4) && !ip.is_link_local())
}

/// 探测 macOS `CoreWLAN` Wi-Fi 接口及射频开关状态；不验证具体手机 GO 组。
pub(super) fn probe() -> P2pStatus {
    autoreleasepool(|_| {
        let Some(iface) = corewlan_default_interface() else {
            return P2pStatus::Unsupported {
                reason: "未检测到可用的 macOS Wi-Fi 接口".to_owned(),
            };
        };
        let power_on: Bool = unsafe { msg_send![iface, powerOn] };
        if !power_on.as_bool() {
            return P2pStatus::Unsupported {
                reason: "macOS Wi-Fi 已关闭，无法加入 Wi-Fi Direct 组".to_owned(),
            };
        }
        let name_obj: *mut AnyObject = unsafe { msg_send![iface, interfaceName] };
        let interface = nsstring_to_string(name_obj).unwrap_or_else(|| "en0".to_owned());
        P2pStatus::Ready {
            backend: P2pBackend::CoreWlan,
            interface,
            interface_guid: String::new(),
            capabilities: P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
            },
        }
    })
}

/// 读取当前 macOS Wi-Fi 接口的真实状态、MAC 与工作频率。
pub(super) fn local_wifi_info() -> Option<WifiInterfaceInfo> {
    autoreleasepool(|_| {
        let iface = corewlan_default_interface()?;
        let name_obj: *mut AnyObject = unsafe { msg_send![iface, interfaceName] };
        let iface_name = nsstring_to_string(name_obj)?;
        let power_on: Bool = unsafe { msg_send![iface, powerOn] };
        let service_active: Bool = unsafe { msg_send![iface, serviceActive] };
        let state = if !power_on.as_bool() {
            WifiConnectionState::Disconnected
        } else if service_active.as_bool() || !interface_ipv4s(&iface_name).is_empty() {
            WifiConnectionState::Connected
        } else {
            WifiConnectionState::Disconnected
        };
        let mac_addr = interface_link_mac(&iface_name)
            .or_else(|| {
                let hw_obj: *mut AnyObject = unsafe { msg_send![iface, hardwareAddress] };
                nsstring_to_string(hw_obj).and_then(|raw| normalize_mac_string(&raw))
            })
            .unwrap_or_default();
        let channel_obj: *mut AnyObject = unsafe { msg_send![iface, wlanChannel] };
        let frequency_mhz = if channel_obj.is_null() {
            DEFAULT_WIFI_FREQ_MHZ
        } else {
            let channel: isize = unsafe { msg_send![channel_obj, channelNumber] };
            wifi_channel_to_mhz(channel)
        };
        Some(WifiInterfaceInfo {
            state,
            mac_addr,
            frequency_mhz,
            interface: Some(NetworkInterfaceId(iface_name)),
        })
    })
}

enum CoreWlanAssociateOutcome {
    Connected,
    NotFound,
    Error(String),
}

fn corewlan_associate_once(ssid: &str, pwd: &str, target_bssid: &str) -> CoreWlanAssociateOutcome {
    autoreleasepool(|_| {
        let Some(iface) = corewlan_default_interface() else {
            return CoreWlanAssociateOutcome::Error("未检测到可用的 macOS Wi-Fi 接口".to_owned());
        };
        let Some(ssid_ns) = nsstring_from_str(ssid) else {
            return CoreWlanAssociateOutcome::Error("P2P SSID 包含非法空字符".to_owned());
        };
        let mut scan_err: *mut AnyObject = ptr::null_mut();
        let networks: *mut AnyObject =
            unsafe { msg_send![iface, scanForNetworksWithName: ssid_ns, error: &mut scan_err] };
        if networks.is_null() {
            return if !scan_err.is_null() {
                CoreWlanAssociateOutcome::Error(nserror_description(scan_err))
            } else {
                CoreWlanAssociateOutcome::NotFound
            };
        }
        let target_network = pick_matching_network(networks, target_bssid);
        let Some(network) = target_network else {
            return CoreWlanAssociateOutcome::NotFound;
        };
        let pwd_ns = if pwd.is_empty() {
            ptr::null_mut()
        } else {
            match nsstring_from_str(pwd) {
                Some(ns) => ns,
                None => return CoreWlanAssociateOutcome::Error("P2P 密码包含非法空字符".to_owned()),
            }
        };
        let mut assoc_err: *mut AnyObject = ptr::null_mut();
        let ok: Bool = unsafe {
            msg_send![
                iface,
                associateToNetwork: network,
                password: pwd_ns,
                error: &mut assoc_err
            ]
        };
        if ok.as_bool() {
            CoreWlanAssociateOutcome::Connected
        } else {
            CoreWlanAssociateOutcome::Error(nserror_description(assoc_err))
        }
    })
}

fn pick_matching_network(networks: *mut AnyObject, target_bssid: &str) -> Option<*mut AnyObject> {
    let wanted = normalize_mac_string(target_bssid);
    let all_objects: *mut AnyObject = unsafe { msg_send![networks, allObjects] };
    if all_objects.is_null() {
        let first: *mut AnyObject = unsafe { msg_send![networks, anyObject] };
        return (!first.is_null()).then_some(first);
    }
    let count: usize = unsafe { msg_send![all_objects, count] };
    if count == 0 {
        return None;
    }
    let mut fallback: Option<*mut AnyObject> = None;
    for index in 0..count {
        let candidate: *mut AnyObject = unsafe { msg_send![all_objects, objectAtIndex: index] };
        if candidate.is_null() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(candidate);
        }
        if let Some(ref wanted_mac) = wanted {
            let bssid_obj: *mut AnyObject = unsafe { msg_send![candidate, bssid] };
            if nsstring_to_string(bssid_obj)
                .and_then(|raw| normalize_mac_string(&raw))
                .as_deref()
                == Some(wanted_mac.as_str())
            {
                return Some(candidate);
            }
        }
    }
    fallback
}

fn run_command_bounded(
    mut command: Command,
    timeout: Duration,
    stop: Option<&StopToken>,
) -> anyhow::Result<Output> {
    if stop.is_some_and(StopToken::is_stopped) {
        anyhow::bail!("macOS Wi-Fi 命令已取消");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if stop.is_some_and(StopToken::is_stopped) {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("macOS Wi-Fi 命令已取消");
        }
        match child.try_wait() {
            Ok(Some(_)) => return Ok(child.wait_with_output()?),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err.into());
            }
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("等待 macOS Wi-Fi 命令超时");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn sleep_cancellable(duration: Duration, stop: &StopToken) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop.is_stopped() {
            return false;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        std::thread::sleep(step);
    }
    !stop.is_stopped()
}

fn looks_like_auth_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("auth")
        || lower.contains("credential")
        || lower.contains("invalid key")
}

/// 持有 macOS P2P 临时关联生命周期；释放时先清理临时网络并恢复原 Wi-Fi，最后释放物理网卡租约。
struct P2pMacosGuard {
    iface_name: String,
    joined_ssid: String,
    peer_ipv4: Option<Ipv4Addr>,
    added_preferred_network: bool,
    was_connected: bool,
    #[allow(dead_code)]
    previous_ssid: Option<String>,
    association_attempted: bool,
    // 必须放在最后一个字段，保证在网络恢复完成后才释放物理网卡租约。
    _session: P2pSessionToken,
}

impl P2pJoinGuard for P2pMacosGuard {}

impl Drop for P2pMacosGuard {
    fn drop(&mut self) {
        if !self.association_attempted {
            return;
        }
        if self.added_preferred_network {
            let mut remove_cmd = Command::new("/usr/sbin/networksetup");
            remove_cmd.args([
                "-removepreferredwirelessnetwork",
                &self.iface_name,
                &self.joined_ssid,
            ]);
            let _ = run_command_bounded(remove_cmd, COMMAND_TIMEOUT, None);
        }
        autoreleasepool(|_| {
            if let Some(iface) = corewlan_default_interface() {
                let _: () = unsafe { msg_send![iface, disassociate] };
            }
        });
        if !self.was_connected {
            return;
        }
        let grace_deadline = Instant::now() + RESTORE_GRACE_BUDGET;
        while Instant::now() < grace_deadline {
            if has_non_p2p_ipv4(&self.iface_name, self.peer_ipv4) {
                info!(
                    interface = %self.iface_name,
                    "macOS Wi-Fi 已在断开 P2P 热点后自动恢复原网络"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        // 触发 airportd 自动重连已保存的首选网络：若关闭射频成功，必须无条件重新打开。
        autoreleasepool(|_| {
            let Some(iface) = corewlan_default_interface() else {
                return;
            };
            let mut off_err: *mut AnyObject = ptr::null_mut();
            let off_ok: Bool = unsafe { msg_send![iface, setPower: Bool::NO, error: &mut off_err] };
            if off_ok.as_bool() {
                std::thread::sleep(Duration::from_millis(250));
                let mut on_err: *mut AnyObject = ptr::null_mut();
                let on_ok: Bool =
                    unsafe { msg_send![iface, setPower: Bool::YES, error: &mut on_err] };
                if on_ok.as_bool() {
                    info!(
                        interface = %self.iface_name,
                        "已通过 CoreWLAN 触发 macOS Wi-Fi 自动回连原首选网络"
                    );
                } else {
                    warn!(
                        interface = %self.iface_name,
                        error = %nserror_description(on_err),
                        "重新开启 macOS Wi-Fi 射频失败"
                    );
                }
            } else {
                debug!(
                    interface = %self.iface_name,
                    error = %nserror_description(off_err),
                    "跳过 CoreWLAN 射频重连触发"
                );
            }
        });
    }
}

/// 按手机下发的 GO 参数关联临时热点并等待 `192.168.49.0/24` DHCP 租约。
pub(super) fn join(cfg: &P2pJoinConfig, stop: &StopToken) -> anyhow::Result<P2pAssociation> {
    stop.check()?;
    let ssid = cfg.ssid.trim().to_owned();
    if ssid.is_empty() {
        return Err(join_error(P2pJoinResult::ScanMiss, "P2P 入组参数未提供 SSID"));
    }
    let pwd = cfg.pwd.trim().to_owned();
    let session = P2pSessionToken::acquire().map_err(|err| {
        join_error(P2pJoinResult::Aborted, format!("{err:#}"))
    })?;
    let info = local_wifi_info().ok_or_else(|| {
        join_error(P2pJoinResult::Aborted, "未检测到可用的 macOS Wi-Fi 接口")
    })?;
    let iface_name = info
        .interface
        .as_ref()
        .map(|id| id.0.clone())
        .unwrap_or_else(|| "en0".to_owned());
    let was_connected = info.state == WifiConnectionState::Connected
        || has_non_p2p_ipv4(&iface_name, cfg.peer_ipv4);
    let previous_ssid = crate::network::preferred_lan_ssid();

    info!(
        %ssid,
        interface = %iface_name,
        channel = cfg.channel,
        band = cfg.band_type,
        "Connecting macOS to phone's Wi-Fi Direct P2P Group Owner"
    );

    let mut guard = P2pMacosGuard {
        iface_name: iface_name.clone(),
        joined_ssid: ssid.clone(),
        peer_ipv4: cfg.peer_ipv4,
        added_preferred_network: false,
        was_connected,
        previous_ssid,
        association_attempted: false,
        _session: session,
    };

    let total_deadline = Instant::now() + JOIN_BUDGET;
    let connect_deadline = Instant::now() + CONNECT_BUDGET;
    let mut connected = false;
    let mut saw_network = false;
    let mut last_error: Option<String> = None;
    let mut tried_networksetup_fallback = false;

    while Instant::now() < connect_deadline.min(total_deadline) {
        stop.check()?;
        guard.association_attempted = true;
        match corewlan_associate_once(&ssid, &pwd, cfg.mac_addr.trim()) {
            CoreWlanAssociateOutcome::Connected => {
                connected = true;
                break;
            }
            CoreWlanAssociateOutcome::NotFound => {
                last_error = Some(format!("未扫描到手机 P2P 热点「{ssid}」"));
            }
            CoreWlanAssociateOutcome::Error(err) => {
                saw_network = true;
                last_error = Some(err.clone());
                warn!(%ssid, error = %err, "CoreWLAN 关联手机 P2P 热点失败");
                if !tried_networksetup_fallback {
                    tried_networksetup_fallback = true;
                    let remaining = connect_deadline
                        .min(total_deadline)
                        .saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        guard.added_preferred_network = true;
                        let mut cmd = Command::new("/usr/sbin/networksetup");
                        cmd.args(macos_networksetup_join_args(&iface_name, &ssid, &pwd));
                        match run_command_bounded(cmd, remaining.min(Duration::from_secs(6)), Some(stop)) {
                            Ok(output) => {
                                let stdout = String::from_utf8_lossy(&output.stdout);
                                let stderr = String::from_utf8_lossy(&output.stderr);
                                if let Some(err_msg) = macos_networksetup_output_error(
                                    &stdout,
                                    &stderr,
                                    output.status.success(),
                                ) {
                                    last_error = Some(err_msg);
                                } else {
                                    connected = true;
                                    break;
                                }
                            }
                            Err(fallback_err) => {
                                stop.check()?;
                                last_error = Some(fallback_err.to_string());
                            }
                        }
                    }
                }
            }
        }
        let remaining = connect_deadline
            .min(total_deadline)
            .saturating_duration_since(Instant::now());
        if remaining <= Duration::from_millis(200) {
            break;
        }
        if !sleep_cancellable(remaining.min(SCAN_RETRY_INTERVAL), stop) {
            stop.check()?;
        }
    }

    if !connected {
        let message = last_error.unwrap_or_else(|| format!("关联手机 P2P 热点「{ssid}」超时"));
        let result = if !saw_network {
            P2pJoinResult::ScanMiss
        } else if looks_like_auth_error(&message) {
            P2pJoinResult::AuthFailed
        } else {
            P2pJoinResult::ConnectTimeout
        };
        return Err(join_error(result, message));
    }

    info!(%ssid, interface = %iface_name, "Associated with phone's Wi-Fi Direct P2P Group Owner");

    let dhcp_deadline = (Instant::now() + DHCP_BUDGET).min(total_deadline);
    loop {
        stop.check()?;
        if let Some(ip) = interface_ipv4s(&iface_name)
            .into_iter()
            .find(|&ip| is_p2p_client_ipv4(ip, cfg.peer_ipv4))
        {
            return Ok(P2pAssociation {
                local_addr: IpAddr::V4(ip),
                interface: NetworkInterfaceId(iface_name),
                guard: Box::new(guard),
            });
        }
        let remaining = dhcp_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(join_error(
                P2pJoinResult::NoDhcpLease,
                format!("已关联手机 P2P 热点「{ssid}」，但未在超时内获得 P2P 网段 IPv4 地址"),
            ));
        }
        if !sleep_cancellable(remaining.min(DHCP_POLL_INTERVAL), stop) {
            stop.check()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wifi_channel_converts_24ghz_5ghz_and_falls_back() {
        assert_eq!(wifi_channel_to_mhz(1), 2412);
        assert_eq!(wifi_channel_to_mhz(6), 2437);
        assert_eq!(wifi_channel_to_mhz(13), 2472);
        assert_eq!(wifi_channel_to_mhz(14), 2484);
        assert_eq!(wifi_channel_to_mhz(36), 5180);
        assert_eq!(wifi_channel_to_mhz(149), 5745);
        assert_eq!(wifi_channel_to_mhz(165), 5825);
        assert_eq!(wifi_channel_to_mhz(0), DEFAULT_WIFI_FREQ_MHZ);
        assert_eq!(wifi_channel_to_mhz(-1), DEFAULT_WIFI_FREQ_MHZ);
        assert_eq!(wifi_channel_to_mhz(999), DEFAULT_WIFI_FREQ_MHZ);
    }

    #[test]
    fn format_and_normalize_mac_reject_invalid_and_zero_addresses() {
        assert_eq!(
            format_mac_bytes(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x01]).as_deref(),
            Some("02:00:00:00:00:01")
        );
        assert!(format_mac_bytes(&[0; 6]).is_none());
        assert!(format_mac_bytes(&[0x02, 0x00]).is_none());
        assert_eq!(
            normalize_mac_string("02:ab:cd:ef:01:23").as_deref(),
            Some("02:AB:CD:EF:01:23")
        );
        assert!(normalize_mac_string("00:00:00:00:00:00").is_none());
        assert!(normalize_mac_string("not-a-mac").is_none());
    }

    #[test]
    fn p2p_client_ipv4_matches_go_subnet_and_excludes_go_and_lan() {
        assert!(is_p2p_client_ipv4(Ipv4Addr::new(192, 168, 49, 2), None));
        assert!(is_p2p_client_ipv4(Ipv4Addr::new(192, 168, 49, 88), None));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(192, 168, 49, 1), None));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(192, 0, 2, 10), None));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(169, 254, 1, 2), None));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(127, 0, 0, 1), None));

        let custom_go = Some(Ipv4Addr::new(192, 0, 2, 1));
        assert!(is_p2p_client_ipv4(Ipv4Addr::new(192, 0, 2, 10), custom_go));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(192, 0, 2, 1), custom_go));
        assert!(!is_p2p_client_ipv4(Ipv4Addr::new(192, 168, 49, 2), custom_go));
    }
}
