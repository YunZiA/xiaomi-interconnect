//! macOS `CoreWLAN` 临时热点关联与原网络恢复实现。
//!
//! 优先通过 `CoreWLAN` 关联手机 GO。命令行兜底可能写入首选网络，
//! 因此关联前记录目标是否已保存，退出时只清理本次加入产生的临时条目。

mod authorization;
mod restore;

use crate::corewlan::{CwNetwork, with_default_interface};
use interconnect_core::driver_api::network::{
    macos_networksetup_join_args, macos_networksetup_output_error,
};
use interconnect_core::driver_api::wifi_p2p::{
    compute_network_fingerprint, desensitized_adapter_fingerprint, CapabilityState,
    ConnectivityState, LiveWifiAssociation, NetworkInterfaceId, P2pAssociation, P2pBackend,
    P2pCapabilities, P2pJoinConfig, P2pJoinError, P2pJoinGuard, P2pJoinResult, P2pSessionToken,
    P2pStatus, PrimaryNetworkSnapshot, RouteInfo, WifiBand, WifiBusType,
    WifiConcurrencyCapabilities, WifiConnectionState, WifiInterfaceInfo, WifiVendor,
};
use interconnect_core::driver_api::StopToken;
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr};
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const APPLE_VENDOR_ID: u16 = 0x106B;
static BACKGROUND_SCAN_SUPPRESSED: AtomicBool = AtomicBool::new(false);

/// 设置投屏或高敏业务期间的后台无线扫描抑制标记。
pub(super) fn set_background_scan_suppressed(suppressed: bool) {
    BACKGROUND_SCAN_SUPPRESSED.store(suppressed, Ordering::Release);
}

/// 查询当前是否处于后台无线扫描抑制状态。
pub(super) fn is_background_scan_suppressed() -> bool {
    BACKGROUND_SCAN_SUPPRESSED.load(Ordering::Acquire)
}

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
    // SAFETY: `head` 为有效输出指针；`getifaddrs` 返回由 libc 分配的链表，函数返回前统一由 `freeifaddrs` 释放。
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 {
        return None;
    }
    let mut result = None;
    let mut current = head;
    while !current.is_null() {
        // SAFETY: `current` 指向 `getifaddrs` 返回链表中的有效节点，在 `freeifaddrs` 前只读有效。
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        if entry.ifa_name.is_null() || entry.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `entry.ifa_name` 非空且由 `getifaddrs` 保证为以 NUL 结尾的 C 字符串。
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy();
        if name != target_iface {
            continue;
        }
        // SAFETY: `entry.ifa_addr` 非空且指向有效 `sockaddr` 头部，读取 `sa_family` 安全。
        let family = unsafe { (*entry.ifa_addr).sa_family as i32 };
        if family != libc::AF_LINK {
            continue;
        }
        let sdl_ptr = entry.ifa_addr as *const libc::sockaddr_dl;
        // SAFETY: 已核对地址族为 `AF_LINK`，按 `sockaddr_dl` 读取固定头部字段安全。
        let sdl = unsafe { &*sdl_ptr };
        let base_offset = std::mem::offset_of!(libc::sockaddr_dl, sdl_data);
        let nlen = usize::from(sdl.sdl_nlen);
        let alen = usize::from(sdl.sdl_alen);
        let total_len = usize::from(sdl.sdl_len);
        if alen == 6 && base_offset.saturating_add(nlen).saturating_add(alen) <= total_len {
            // SAFETY: 已校验 `base_offset + nlen + alen <= total_len`，偏移后指针位于同一 `sockaddr_dl` 对象边界内。
            let mac_ptr = unsafe { (sdl_ptr as *const u8).add(base_offset + nlen) };
            // SAFETY: 已确认 `alen == 6` 且完整落在 `sdl_len` 字节边界内，构造 6 字节只读切片安全。
            let mac_slice = unsafe { std::slice::from_raw_parts(mac_ptr, 6) };
            if let Some(mac) = format_mac_bytes(mac_slice) {
                result = Some(mac);
                break;
            }
        }
    }
    // SAFETY: `head` 为本次 `getifaddrs` 成功返回的链表头指针，且此后不再解引用任何节点。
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
    with_default_interface(|iface| {
        if !iface.power_on() {
            return P2pStatus::Unsupported {
                reason: "macOS Wi-Fi 已关闭，无法加入 Wi-Fi Direct 组".to_owned(),
            };
        }
        let interface = iface.interface_name().unwrap_or_else(|| "en0".to_owned());
        P2pStatus::Ready {
            backend: P2pBackend::CoreWlan,
            interface,
            interface_guid: String::new(),
            capabilities: P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: false,
            },
        }
    })
    .unwrap_or_else(|| P2pStatus::Unsupported {
        reason: "未检测到可用的 macOS Wi-Fi 接口".to_owned(),
    })
}

/// 读取当前 macOS 系统产品版本号（例如 `macOS 15.4`）。
pub(super) fn macos_os_version() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `kern.osproductversion` 为只读内核字符串参数；`buf` 为 64 字节已初始化可写缓冲区，`len` 标明其容量，写入指针为 null。
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let slice = &buf[..len.min(buf.len())];
    let text = CStr::from_bytes_until_nul(slice)
        .ok()
        .map(|c| c.to_string_lossy().trim().to_owned())
        .unwrap_or_else(|| String::from_utf8_lossy(slice).trim().to_owned());
    (!text.is_empty()).then(|| format!("macOS {text}"))
}

/// 根据 `networksetup -listallhardwareports` 中的硬件端口名区分内置与外接 USB 无线网卡。
pub(super) fn classify_macos_hardware_port(port_name: &str) -> WifiBusType {
    if port_name.to_ascii_lowercase().contains("usb") {
        WifiBusType::Usb
    } else {
        WifiBusType::Integrated
    }
}

/// 从 `networksetup -listallhardwareports` 输出中查找指定 BSD 接口对应的硬件端口名。
pub(super) fn parse_hardware_port_for_device(output: &str, target_device: &str) -> Option<String> {
    let mut current_port: Option<&str> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(port) = trimmed.strip_prefix("Hardware Port:") {
            current_port = Some(port.trim());
        } else if let Some(dev) = trimmed.strip_prefix("Device:") {
            if dev.trim() == target_device {
                return current_port.map(str::to_owned);
            }
            current_port = None;
        }
    }
    None
}

fn detect_bus_type(iface_name: &str) -> WifiBusType {
    let mut cmd = Command::new("/usr/sbin/networksetup");
    cmd.arg("-listallhardwareports");
    let Ok(output) = run_command_bounded(cmd, Duration::from_secs(2), &|| true) else {
        return WifiBusType::Integrated;
    };
    if !output.status.success() {
        return WifiBusType::Integrated;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_hardware_port_for_device(&stdout, iface_name)
        .map(|port| classify_macos_hardware_port(&port))
        .unwrap_or(WifiBusType::Integrated)
}

/// 解析 `/sbin/route -n get default` 输出中的默认路由接口与 IPv4 网关。
pub(super) fn parse_macos_default_route(output: &str) -> Option<RouteInfo> {
    let mut interface: Option<String> = None;
    let mut gateway: Option<IpAddr> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("interface:") {
            let name = val.trim();
            if !name.is_empty() {
                interface = Some(name.to_owned());
            }
        } else if let Some(val) = trimmed.strip_prefix("gateway:") {
            if let Ok(ip) = val.trim().parse::<IpAddr>() {
                gateway = Some(ip);
            }
        }
    }
    interface.map(|iface| RouteInfo {
        interface: NetworkInterfaceId(iface),
        gateway,
        metric: 0,
    })
}

fn default_route_info() -> Option<RouteInfo> {
    let mut cmd = Command::new("/sbin/route");
    cmd.args(["-n", "get", "default"]);
    let output = run_command_bounded(cmd, Duration::from_secs(1), &|| true).ok()?;
    if !output.status.success() {
        return None;
    }
    parse_macos_default_route(&String::from_utf8_lossy(&output.stdout))
}

/// 返回 macOS 保守无线并发能力画像：`sta_go` / `sta_gc` 固定 `Unsupported`。
pub(super) fn concurrency_capabilities(iface_hint: Option<&str>) -> WifiConcurrencyCapabilities {
    let info = local_wifi_info();
    let iface_name = iface_hint
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| info.as_ref().and_then(|i| i.interface.as_ref().map(|id| id.0.clone())))
        .unwrap_or_else(|| "en0".to_owned());
    let bus_type = detect_bus_type(&iface_name);
    let mut bands = vec![WifiBand::Band24Ghz, WifiBand::Band5Ghz];
    if let Some(freq) = info.as_ref().map(|i| i.frequency_mhz) {
        if let Some(band) = WifiBand::from_frequency_mhz(freq) {
            if !bands.contains(&band) {
                bands.push(band);
            }
        }
    }
    WifiConcurrencyCapabilities {
        vendor: WifiVendor::Apple,
        vendor_id: Some(APPLE_VENDOR_ID),
        device_id: None,
        bus_type,
        driver_version: None,
        os_version: macos_os_version(),
        adapter_fingerprint: desensitized_adapter_fingerprint(
            Some(APPLE_VENDOR_ID),
            None,
            bus_type,
            &iface_name,
        ),
        sta_go: CapabilityState::Unsupported,
        sta_gc: CapabilityState::Unsupported,
        dual_sta: CapabilityState::Unsupported,
        same_channel: CapabilityState::Unsupported,
        multi_channel: CapabilityState::Unsupported,
        bands,
        max_concurrent_channels: None,
    }
}

/// 基于 `CoreWLAN`、`getifaddrs` 与系统默认网关采集当前主网络快照。
pub(super) fn snapshot_primary_network() -> Option<PrimaryNetworkSnapshot> {
    let info = local_wifi_info()?;
    let iface_name = info.interface?.0;
    let local_addresses: Vec<IpAddr> = interface_ipv4s(&iface_name)
        .into_iter()
        .map(IpAddr::V4)
        .collect();
    let default_route = default_route_info();
    let connected = info.state == WifiConnectionState::Connected
        || (info.state == WifiConnectionState::Unknown && !local_addresses.is_empty());
    let network_token = crate::network::preferred_lan_ssid_live().unwrap_or_default();
    let network_fingerprint = compute_network_fingerprint(&iface_name, &network_token);
    let connectivity = if !connected {
        ConnectivityState::Disconnected
    } else if default_route.is_some() {
        ConnectivityState::Online
    } else if !local_addresses.is_empty() {
        ConnectivityState::LocalOnly
    } else {
        ConnectivityState::Unknown
    };
    Some(PrimaryNetworkSnapshot {
        connected,
        interface: NetworkInterfaceId(iface_name),
        network_fingerprint,
        local_addresses,
        default_route,
        frequency_mhz: connected.then_some(info.frequency_mhz),
        connectivity,
    })
}

/// 读取当前 macOS Wi-Fi 接口的真实状态、MAC 与工作频率。
pub(super) fn local_wifi_info() -> Option<WifiInterfaceInfo> {
    with_default_interface(|iface| {
        let iface_name = iface.interface_name()?;
        let state = if !iface.power_on() {
            WifiConnectionState::Disconnected
        } else if iface.service_active() || !interface_ipv4s(&iface_name).is_empty() {
            WifiConnectionState::Connected
        } else {
            WifiConnectionState::Disconnected
        };
        let mac_addr = interface_link_mac(&iface_name)
            .or_else(|| {
                iface
                    .hardware_address()
                    .and_then(|raw| normalize_mac_string(&raw))
            })
            .unwrap_or_default();
        let frequency_mhz = iface
            .wlan_channel_number()
            .map(wifi_channel_to_mhz)
            .unwrap_or(DEFAULT_WIFI_FREQ_MHZ);
        Some(WifiInterfaceInfo {
            state,
            mac_addr,
            frequency_mhz,
            interface: Some(NetworkInterfaceId(iface_name)),
        })
    })
    .flatten()
}

/// 实时读取当前 macOS Wi-Fi 接口的连接状态与关联 SSID（受 macOS 定位权限遮蔽时回退 `None`）。
pub(super) fn live_wifi_association() -> Option<LiveWifiAssociation> {
    let info = local_wifi_info()?;
    let connected_ssid = if info.state == WifiConnectionState::Connected {
        crate::network::preferred_lan_ssid_live()
    } else {
        None
    };
    Some(LiveWifiAssociation {
        state: info.state,
        connected_ssid,
        interface: info.interface,
    })
}

enum CoreWlanAssociateOutcome {
    Connected,
    NotFound,
    Cancelled,
    Error(String),
}

/// CoreWLAN 单次关联未直接成功时，下一步应执行的降级动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinFallbackAction {
    /// 先尝试免定位权限的 `/usr/sbin/networksetup` 兜底关联。
    TryNetworksetup,
    /// `networksetup` 兜底已失败且扫描仍未命中时，作为最后手段请求 CoreLocation 扫描授权。
    RequestLocationAuth,
    /// 无需额外降级动作，继续按重试预算轮询扫描。
    RetryOnly,
}

/// `NotFound` 场景下允许通过免定位 `networksetup` 尝试关联的最大次数（首次 + 2 次瞬时重试），
/// 覆盖手机 P2P GO 尚未开始广播的冷启动窗口，避免过早回退到 `CoreLocation`。
const MAX_NETWORKSETUP_NOT_FOUND_ATTEMPTS: u8 = 3;

/// P2P 入组循环的降级决策状态机（免定位优先：`networksetup` 先于 `CoreLocation`）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct JoinFallbackState {
    networksetup_attempts: u8,
    networksetup_stopped: bool,
    requested_location_auth: bool,
}

impl JoinFallbackState {
    /// 记录一次 `networksetup` 失败；若表现为鉴权/口令错误，则立即停止后续兜底重试且不再请求定位授权。
    fn note_networksetup_failure(&mut self, err_msg: &str) {
        if looks_like_auth_error(err_msg) {
            self.networksetup_stopped = true;
        }
    }

    /// 根据本次 `CoreWLAN` 失败类型推进状态并返回下一步降级动作。
    ///
    /// 约束：
    /// - `NotFound` 在未触发终止条件时优先尝试最多 `MAX_NETWORKSETUP_NOT_FOUND_ATTEMPTS` 次免定位 `networksetup` 兜底；
    /// - 仅在 `NotFound`、未因鉴权错误中止且 `networksetup` 重试耗尽后，才允许最多请求一次 `CoreLocation` 授权；
    /// - `Error` 场景最多尝试一次 `networksetup` 兜底，绝不主动请求 `CoreLocation` 授权。
    fn decide(&mut self, outcome: &CoreWlanAssociateOutcome) -> JoinFallbackAction {
        match outcome {
            CoreWlanAssociateOutcome::NotFound => {
                if !self.networksetup_stopped
                    && self.networksetup_attempts < MAX_NETWORKSETUP_NOT_FOUND_ATTEMPTS
                {
                    self.networksetup_attempts += 1;
                    JoinFallbackAction::TryNetworksetup
                } else if !self.networksetup_stopped && !self.requested_location_auth {
                    self.requested_location_auth = true;
                    JoinFallbackAction::RequestLocationAuth
                } else {
                    JoinFallbackAction::RetryOnly
                }
            }
            CoreWlanAssociateOutcome::Error(_) => {
                if !self.networksetup_stopped && self.networksetup_attempts == 0 {
                    self.networksetup_attempts += 1;
                    JoinFallbackAction::TryNetworksetup
                } else {
                    JoinFallbackAction::RetryOnly
                }
            }
            CoreWlanAssociateOutcome::Connected | CoreWlanAssociateOutcome::Cancelled => {
                JoinFallbackAction::RetryOnly
            }
        }
    }
}

enum NetworksetupJoinOutcome {
    Connected { temporary_preference: bool },
    Cancelled,
    Failed(String),
}

/// 通过免定位权限的 `/usr/sbin/networksetup` 尝试一次临时热点关联，
/// 关联前记录目标是否原本未保存，以便退出时仅清理本次新增的首选项条目。
fn try_networksetup_join(
    iface_name: &str,
    ssid: &str,
    pwd: &str,
    deadline: Instant,
    active: &dyn Fn() -> bool,
    commit_associate: &dyn Fn() -> bool,
    association_attempted: &mut bool,
) -> NetworksetupJoinOutcome {
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return NetworksetupJoinOutcome::Failed(
            "剩余入组预算不足，跳过 networksetup 兜底".to_owned(),
        );
    }
    let temporary = restore::is_unsaved(iface_name, ssid, active);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return NetworksetupJoinOutcome::Failed(
            "剩余入组预算不足，跳过 networksetup 兜底".to_owned(),
        );
    }
    if !commit_associate() {
        return NetworksetupJoinOutcome::Cancelled;
    }
    *association_attempted = true;
    let mut cmd = Command::new("/usr/sbin/networksetup");
    cmd.args(macos_networksetup_join_args(iface_name, ssid, pwd));
    match run_command_bounded(cmd, remaining.min(Duration::from_secs(6)), active) {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some(err_msg) =
                macos_networksetup_output_error(&stdout, &stderr, output.status.success())
            {
                NetworksetupJoinOutcome::Failed(err_msg)
            } else {
                NetworksetupJoinOutcome::Connected {
                    temporary_preference: temporary,
                }
            }
        }
        Err(fallback_err) => {
            if !active() {
                NetworksetupJoinOutcome::Cancelled
            } else {
                NetworksetupJoinOutcome::Failed(fallback_err.to_string())
            }
        }
    }
}

fn corewlan_associate_once(
    ssid: &str,
    pwd: &str,
    target_bssid: &str,
    will_associate: &dyn Fn() -> bool,
    attempted: &mut bool,
) -> CoreWlanAssociateOutcome {
    if is_background_scan_suppressed() {
        warn!("后台无线扫描处于抑制状态，跳过 CoreWLAN 主动扫描以避免投屏卡顿");
        return CoreWlanAssociateOutcome::NotFound;
    }
    with_default_interface(|iface| {
        let networks = match iface.scan_for_networks(ssid, true) {
            Ok(list) => list,
            Err(err) => return CoreWlanAssociateOutcome::Error(err),
        };
        let Some(network) = pick_matching_network(&networks, target_bssid) else {
            return CoreWlanAssociateOutcome::NotFound;
        };
        // 扫描是阻塞调用，用户可能在扫描期间连接了其他 Wi-Fi、取消传输或收回入组许可。
        if !will_associate() {
            return CoreWlanAssociateOutcome::Cancelled;
        }
        *attempted = true;
        match iface.associate(network, pwd) {
            Ok(()) => CoreWlanAssociateOutcome::Connected,
            Err(err) => CoreWlanAssociateOutcome::Error(err),
        }
    })
    .unwrap_or_else(|| CoreWlanAssociateOutcome::Error("未检测到可用的 macOS Wi-Fi 接口".to_owned()))
}

fn pick_matching_network<'pool>(
    networks: &[CwNetwork<'pool>],
    target_bssid: &str,
) -> Option<CwNetwork<'pool>> {
    let wanted = normalize_mac_string(target_bssid);
    let mut fallback: Option<CwNetwork<'pool>> = None;
    for &candidate in networks {
        if fallback.is_none() {
            fallback = Some(candidate);
        }
        if let Some(ref wanted_mac) = wanted {
            if candidate
                .bssid()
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
    active: &dyn Fn() -> bool,
) -> anyhow::Result<Output> {
    if !active() {
        anyhow::bail!("macOS Wi-Fi 命令已取消");
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    loop {
        if !active() {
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

fn sleep_cancellable(duration: Duration, active: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if !active() {
            return false;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        std::thread::sleep(step);
    }
    active()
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
    temporary_preference: bool,
    was_connected: bool,
    previous_ssid: Option<String>,
    association_attempted: bool,
    associated: bool,
    had_p2p_address: bool,
    // 必须放在最后一个字段，保证在网络恢复完成后才释放物理网卡租约。
    _session: P2pSessionToken,
}

impl P2pJoinGuard for P2pMacosGuard {}

impl Drop for P2pMacosGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 按手机下发的 GO 参数关联临时热点并等待对应子网的 DHCP 租约。
pub(super) fn join(
    cfg: &P2pJoinConfig,
    stop: &StopToken,
    permitted: &dyn Fn() -> bool,
    will_associate: &dyn Fn() -> bool,
) -> anyhow::Result<P2pAssociation> {
    stop.check()?;
    let active = || !stop.is_stopped() && permitted();
    let commit_associate = || !stop.is_stopped() && will_associate();
    let cancelled = || join_error(P2pJoinResult::Aborted, "入组已取消或许可已撤销");
    if !active() {
        return Err(cancelled());
    }
    let ssid = cfg.ssid.trim().to_owned();
    if ssid.is_empty() {
        return Err(join_error(P2pJoinResult::ScanMiss, "P2P 入组参数未提供 SSID"));
    }
    // 透传本轮协商得到的口令，首尾空格也可能属于口令本身。
    let pwd = cfg.pwd.as_str();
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
    let previous_ssid = crate::network::preferred_lan_ssid_live();

    info!(
        interface = %iface_name,
        channel = cfg.channel,
        band = cfg.band_type,
        "开始关联手机临时热点"
    );

    let mut guard = P2pMacosGuard {
        iface_name: iface_name.clone(),
        joined_ssid: ssid.clone(),
        peer_ipv4: cfg.peer_ipv4,
        temporary_preference: false,
        was_connected,
        previous_ssid,
        association_attempted: false,
        associated: false,
        had_p2p_address: interface_ipv4s(&iface_name)
            .into_iter()
            .any(|ip| is_p2p_client_ipv4(ip, cfg.peer_ipv4)),
        _session: session,
    };

    let total_deadline = Instant::now() + JOIN_BUDGET;
    let connect_deadline = Instant::now() + CONNECT_BUDGET;
    let mut saw_network = false;
    let mut last_error: Option<String> = None;
    let mut fallback_state = JoinFallbackState::default();

    while Instant::now() < connect_deadline.min(total_deadline) {
        if !active() {
            return Err(cancelled());
        }
        let outcome = corewlan_associate_once(
            &ssid,
            pwd,
            cfg.mac_addr.trim(),
            &commit_associate,
            &mut guard.association_attempted,
        );
        match outcome {
            CoreWlanAssociateOutcome::Cancelled => return Err(cancelled()),
            CoreWlanAssociateOutcome::Connected => {
                guard.associated = true;
                break;
            }
            CoreWlanAssociateOutcome::NotFound => {
                last_error.get_or_insert_with(|| "未扫描到手机 P2P 热点".to_owned());
            }
            CoreWlanAssociateOutcome::Error(ref err) => {
                saw_network = true;
                last_error = Some(err.clone());
                warn!("CoreWLAN 关联手机 P2P 热点失败");
            }
        }

        match fallback_state.decide(&outcome) {
            JoinFallbackAction::TryNetworksetup => {
                match try_networksetup_join(
                    &iface_name,
                    &ssid,
                    pwd,
                    connect_deadline.min(total_deadline),
                    &active,
                    &commit_associate,
                    &mut guard.association_attempted,
                ) {
                    NetworksetupJoinOutcome::Connected {
                        temporary_preference,
                    } => {
                        guard.associated = true;
                        guard.temporary_preference = temporary_preference;
                        break;
                    }
                    NetworksetupJoinOutcome::Cancelled => return Err(cancelled()),
                    NetworksetupJoinOutcome::Failed(err_msg) => {
                        fallback_state.note_networksetup_failure(&err_msg);
                        if looks_like_auth_error(&err_msg) {
                            saw_network = true;
                        }
                        last_error = Some(err_msg);
                    }
                }
            }
            JoinFallbackAction::RequestLocationAuth => {
                if active() {
                    authorization::request_for_scan();
                }
            }
            JoinFallbackAction::RetryOnly => {}
        }

        let remaining = connect_deadline
            .min(total_deadline)
            .saturating_duration_since(Instant::now());
        if remaining <= Duration::from_millis(200) {
            break;
        }
        if !sleep_cancellable(remaining.min(SCAN_RETRY_INTERVAL), &active) {
            return Err(cancelled());
        }
    }

    if !guard.associated {
        let message = last_error.unwrap_or_else(|| "关联手机 P2P 热点超时".to_owned());
        let result = if !saw_network {
            P2pJoinResult::ScanMiss
        } else if looks_like_auth_error(&message) {
            P2pJoinResult::AuthFailed
        } else {
            P2pJoinResult::ConnectTimeout
        };
        return Err(join_error(result, message));
    }

    crate::network::invalidate_ssid_cache();
    info!(interface = %iface_name, "已关联手机临时热点");

    let dhcp_deadline = (Instant::now() + DHCP_BUDGET).min(total_deadline);
    loop {
        if !active() {
            return Err(cancelled());
        }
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
                "已关联手机 P2P 热点，但未在超时内获得 P2P 网段 IPv4 地址",
            ));
        }
        if !sleep_cancellable(remaining.min(DHCP_POLL_INTERVAL), &active) {
            return Err(cancelled());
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

    #[test]
    fn parse_macos_default_route_extracts_interface_and_gateway() {
        let sample = "\
   route to: default
destination: default
       mask: default
    gateway: 192.0.2.1
  interface: en0
      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>
";
        let route = parse_macos_default_route(sample).expect("应解析出默认路由");
        assert_eq!(route.interface, NetworkInterfaceId("en0".into()));
        assert_eq!(route.gateway, Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert!(parse_macos_default_route("route: writing to routing socket: not in table").is_none());
    }

    #[test]
    fn hardware_port_classification_distinguishes_integrated_and_usb() {
        let ports = "\
Hardware Port: Wi-Fi
Device: en0
Ethernet Address: 02:00:00:00:00:01

Hardware Port: USB 802.11n NIC
Device: en5
Ethernet Address: 02:00:00:00:00:02
";
        assert_eq!(
            parse_hardware_port_for_device(ports, "en0").as_deref(),
            Some("Wi-Fi")
        );
        assert_eq!(
            parse_hardware_port_for_device(ports, "en5").as_deref(),
            Some("USB 802.11n NIC")
        );
        assert_eq!(classify_macos_hardware_port("Wi-Fi"), WifiBusType::Integrated);
        assert_eq!(classify_macos_hardware_port("USB 802.11n NIC"), WifiBusType::Usb);
    }

    #[test]
    fn os_version_and_snapshot_do_not_panic() {
        let ver = macos_os_version().expect("macOS sysctl 应返回系统版本");
        assert!(ver.starts_with("macOS "));
        let _ = snapshot_primary_network();
    }

    #[test]
    fn fallback_state_retries_networksetup_three_times_before_corelocation_on_not_found() {
        let mut state = JoinFallbackState::default();
        for _ in 0..MAX_NETWORKSETUP_NOT_FOUND_ATTEMPTS {
            assert_eq!(
                state.decide(&CoreWlanAssociateOutcome::NotFound),
                JoinFallbackAction::TryNetworksetup
            );
            state.note_networksetup_failure("Could not find network");
        }
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::RequestLocationAuth
        );
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::RetryOnly
        );
    }

    #[test]
    fn fallback_state_stops_retries_and_skips_corelocation_on_auth_error() {
        let mut state = JoinFallbackState::default();
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::TryNetworksetup
        );
        state.note_networksetup_failure("Failed to join network: invalid password");
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::RetryOnly
        );
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::Error("assoc error".into())),
            JoinFallbackAction::RetryOnly
        );
        assert!(!state.requested_location_auth);
    }

    #[test]
    fn fallback_state_tries_networksetup_once_without_corelocation_on_error() {
        let mut state = JoinFallbackState::default();
        let err = CoreWlanAssociateOutcome::Error("association failed".into());
        assert_eq!(state.decide(&err), JoinFallbackAction::TryNetworksetup);
        assert_eq!(state.decide(&err), JoinFallbackAction::RetryOnly);
        assert!(!state.requested_location_auth);
    }

    #[test]
    fn fallback_state_exhausts_remaining_attempts_then_requests_corelocation_once_after_error() {
        let mut state = JoinFallbackState::default();
        let err = CoreWlanAssociateOutcome::Error("scan error".into());
        assert_eq!(state.decide(&err), JoinFallbackAction::TryNetworksetup);
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::TryNetworksetup
        );
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::TryNetworksetup
        );
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::RequestLocationAuth
        );
        assert_eq!(
            state.decide(&CoreWlanAssociateOutcome::NotFound),
            JoinFallbackAction::RetryOnly
        );
    }
}
