//! Linux 无线网卡硬件识别、`nl80211` 并发接口组合探测与主网络快照采集。
//!
//! 所有探测均以非特权只读方式运行；当内核权限受限、无无线网卡或 Netlink 不可用时
//! 保守回退为 `CapabilityState::Unsupported`，绝不 panic。

use interconnect_core::driver_api::wifi_p2p::{
    classify_linux_subsystem, compute_network_fingerprint, desensitized_adapter_fingerprint,
    parse_nl80211_interface_combinations, parse_sysfs_hex_id, ConnectivityState, NetworkInterfaceId,
    Nl80211InterfaceCombination, PrimaryNetworkSnapshot, RouteInfo, WifiBand, WifiBusType,
    WifiConcurrencyCapabilities, WifiConnectionState, WifiVendor,
};
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::process::Command;

const NETLINK_GENERIC: libc::c_int = 16;
const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

const NL80211_CMD_GET_WIPHY: u8 = 1;
const NL80211_ATTR_WIPHY: u16 = 1;
const NL80211_ATTR_WIPHY_BANDS: u16 = 22;
const NL80211_ATTR_INTERFACE_COMBINATIONS: u16 = 120;
const NL80211_ATTR_SPLIT_WIPHY_DUMP: u16 = 174;

const NLM_F_REQUEST: u16 = 0x0001;
const NLM_F_DUMP: u16 = 0x0300;
const NLMSG_NOOP: u16 = 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLA_TYPE_MASK: u16 = 0x3fff;

/// 与并发能力快照对应的入组接口类型，不能在入组失败后自行替换。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClientMode {
    Managed,
    P2p,
}

/// Netlink 套接字的 RAII 封装，确保退出时释放文件描述符。
struct NetlinkSocket(libc::c_int);

impl NetlinkSocket {
    fn open_generic() -> Option<Self> {
        // SAFETY: `libc::socket` 仅打开只读查询用的 Generic Netlink 套接字并设置 CLOEXEC，若失败返回负值则直接返回 `None`。
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                NETLINK_GENERIC,
            )
        };
        if fd < 0 {
            return None;
        }
        let socket = Self(fd);
        let timeout = libc::timeval {
            tv_sec: 0,
            tv_usec: 500_000,
        };
        // SAFETY: `socket.0` 为本对象独占持有的有效 Netlink 描述符，`&timeout` 指向已初始化的 `libc::timeval` 且长度精确匹配。
        unsafe {
            libc::setsockopt(
                socket.0,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&timeout as *const libc::timeval).cast::<libc::c_void>(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
            libc::setsockopt(
                socket.0,
                libc::SOL_SOCKET,
                libc::SO_SNDTIMEO,
                (&timeout as *const libc::timeval).cast::<libc::c_void>(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }
        // SAFETY: `libc::sockaddr_nl` 为全零合法的 C POD 结构体。
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = 0;
        // SAFETY: `socket.0` 为有效描述符，`&addr` 指向已初始化的 `libc::sockaddr_nl` 且字节长度准确。
        let bound = unsafe {
            libc::bind(
                socket.0,
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if bound < 0 {
            return None;
        }
        Some(socket)
    }

    fn send(&self, payload: &[u8]) -> bool {
        // SAFETY: `libc::sockaddr_nl` 为全零合法的 C POD 结构体。
        let mut dst: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        dst.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: `self.0` 在 `NetlinkSocket` 存活期间有效，`payload` 与 `dst` 指针及长度均与有效借用一致。
        let sent = unsafe {
            libc::sendto(
                self.0,
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                0,
                (&dst as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        sent >= 0 && (sent as usize) == payload.len()
    }

    fn recv_into(&self, buf: &mut [u8]) -> Option<usize> {
        // SAFETY: `self.0` 在 `NetlinkSocket` 存活期间有效，`buf` 为独占可写切片，指针与长度完全匹配。
        let received = unsafe {
            libc::recv(
                self.0,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
                0,
            )
        };
        if received <= 0 {
            return None;
        }
        Some(received as usize)
    }
}

impl Drop for NetlinkSocket {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `NetlinkSocket` 独占所有权且仅在 `Drop` 中关闭一次。
        unsafe {
            libc::close(self.0);
        }
    }
}

fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 发现系统中的首个无线网络接口名（优先物理 STA 接口，跳过临时 `p2p` 接口）。
pub(super) fn find_primary_wireless_interface() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    let mut fallback: Option<String> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_wireless = entry.path().join("wireless").is_dir()
            || entry.path().join("phy80211").exists();
        if !is_wireless {
            continue;
        }
        if !name.starts_with("p2p") {
            return Some(name);
        }
        if fallback.is_none() {
            fallback = Some(name);
        }
    }
    fallback
}

/// 通过 `/sys/class/net/<iface>/operstate` 判断无线接口连接状态。
pub(super) fn query_interface_connection_state(iface: &str) -> WifiConnectionState {
    let path = format!("/sys/class/net/{iface}/operstate");
    match read_trimmed(path).as_deref() {
        Some(state) => parse_operstate(state),
        None => WifiConnectionState::Unknown,
    }
}

pub(super) fn parse_operstate(raw: &str) -> WifiConnectionState {
    match raw.trim().to_ascii_lowercase().as_str() {
        "up" => WifiConnectionState::Connected,
        "down" | "lowerlayerdown" | "notpresent" => WifiConnectionState::Disconnected,
        _ => WifiConnectionState::Unknown,
    }
}

/// 通过 `iw dev <iface> link` 实时查询无线接口的 802.11 关联状态与当前 SSID；命令不可用时返回 `None`。
pub(super) fn query_live_iw_link(iface: &str) -> Option<(WifiConnectionState, Option<String>)> {
    let output = Command::new("iw").args(["dev", iface, "link"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_iw_link_association(&String::from_utf8_lossy(&output.stdout))
}

/// 解析 `iw dev <iface> link` 输出中的实时关联状态与 SSID。
pub(super) fn parse_iw_link_association(
    stdout: &str,
) -> Option<(WifiConnectionState, Option<String>)> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("Not connected") {
        return Some((WifiConnectionState::Disconnected, None));
    }
    if trimmed.contains("Connected to ") {
        let ssid = stdout.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("SSID:")?.trim();
            (!rest.is_empty()).then(|| rest.to_owned())
        });
        return Some((WifiConnectionState::Connected, ssid));
    }
    None
}

/// 读取指定无线接口当前工作频率（MHz）；未关联或不可读时返回 `None`。
pub(super) fn read_interface_frequency_mhz(iface: &str) -> Option<u32> {
    let output = Command::new("iw").args(["dev", iface, "link"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_iw_link_frequency(&String::from_utf8_lossy(&output.stdout)).or_else(|| {
        // AP/GO 模式下 `iw dev <iface> link` 无输出，改查 `iw dev <iface> info`。
        let info = Command::new("iw").args(["dev", iface, "info"]).output().ok()?;
        if !info.status.success() {
            return None;
        }
        parse_iw_info_frequency(&String::from_utf8_lossy(&info.stdout))
    })
}

pub(super) fn parse_iw_link_frequency(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("freq:") {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(parsed) = tok.parse::<f64>() {
                    let mhz = parsed as u32;
                    if mhz >= 2400 {
                        return Some(mhz);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn parse_iw_info_frequency(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("channel ") {
            if let Some(open) = rest.find('(') {
                let after = &rest[open + 1..];
                if let Some(tok) = after.split_whitespace().next() {
                    if let Ok(mhz) = tok.parse::<u32>() {
                        if mhz >= 2400 {
                            return Some(mhz);
                        }
                    }
                }
            }
        }
    }
    None
}

/// 将 2.4/5 GHz 中心频率（MHz）或信道号换算为 `(nmcli_band, channel)`。
pub(super) fn frequency_to_band_and_channel(value: u32) -> Option<(&'static str, u32)> {
    let channel = match value {
        2412..=2472 if (value - 2407) % 5 == 0 => (value - 2407) / 5,
        2484 => 14,
        5180..=5885 if value % 5 == 0 => (value - 5000) / 5,
        _ => value,
    };
    match channel {
        1..=14 => Some(("bg", channel)),
        36..=177 => Some(("a", channel)),
        _ => None,
    }
}

fn read_phy_index(iface: &str) -> Option<u32> {
    read_trimmed(format!("/sys/class/net/{iface}/phy80211/index"))?.parse::<u32>().ok()
}

fn read_sysfs_hardware_identity(
    iface: &str,
) -> (
    WifiVendor,
    Option<u16>,
    Option<u16>,
    WifiBusType,
    Option<String>,
    Option<String>,
) {
    let device_dir = Path::new("/sys/class/net").join(iface).join("device");
    let vendor_id = read_trimmed(device_dir.join("vendor")).and_then(|s| parse_sysfs_hex_id(&s));
    let device_id = read_trimmed(device_dir.join("device")).and_then(|s| parse_sysfs_hex_id(&s));
    let vendor = vendor_id
        .map(WifiVendor::from_vendor_id)
        .unwrap_or(WifiVendor::Unknown);
    let bus_type = std::fs::read_link(device_dir.join("subsystem"))
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| classify_linux_subsystem(&name.to_string_lossy()))
        })
        .unwrap_or(WifiBusType::Unknown);
    let kernel_release = read_trimmed("/proc/sys/kernel/osrelease");
    let module_version = read_trimmed(device_dir.join("driver/module/version"));
    let driver_name = std::fs::read_link(device_dir.join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let driver_version = match (module_version, driver_name, &kernel_release) {
        (Some(ver), _, _) => Some(ver),
        (None, Some(drv), Some(kern)) => Some(format!("{drv} ({kern})")),
        (None, Some(drv), None) => Some(drv),
        (None, None, Some(kern)) => Some(kern.clone()),
        (None, None, None) => None,
    };
    let os_version = kernel_release.map(|k| format!("Linux {k}"));
    (
        vendor,
        vendor_id,
        device_id,
        bus_type,
        driver_version,
        os_version,
    )
}

const fn align4(len: usize) -> usize {
    (len + 3) & !3
}

fn append_nla(buf: &mut Vec<u8>, attr_type: u16, payload: &[u8]) {
    let nla_len = (4 + payload.len()) as u16;
    buf.extend_from_slice(&nla_len.to_ne_bytes());
    buf.extend_from_slice(&attr_type.to_ne_bytes());
    buf.extend_from_slice(payload);
    let pad = align4(payload.len()) - payload.len();
    buf.resize(buf.len() + pad, 0);
}

fn build_genl_message(
    nlmsg_type: u16,
    flags: u16,
    seq: u32,
    cmd: u8,
    version: u8,
    attrs: &[u8],
) -> Vec<u8> {
    let total_len = (16 + 4 + attrs.len()) as u32;
    let mut msg = Vec::with_capacity(total_len as usize);
    // nlmsghdr: nlmsg_len(4) + nlmsg_type(2) + nlmsg_flags(2) + nlmsg_seq(4) + nlmsg_pid(4)
    msg.extend_from_slice(&total_len.to_ne_bytes());
    msg.extend_from_slice(&nlmsg_type.to_ne_bytes());
    msg.extend_from_slice(&flags.to_ne_bytes());
    msg.extend_from_slice(&seq.to_ne_bytes());
    msg.extend_from_slice(&0u32.to_ne_bytes());
    // genlmsghdr: cmd(1) + version(1) + reserved(2)
    msg.push(cmd);
    msg.push(version);
    msg.extend_from_slice(&0u16.to_ne_bytes());
    msg.extend_from_slice(attrs);
    msg
}

fn iter_nlas(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if bytes.len() < 4 {
            return None;
        }
        let nla_len = u16::from_ne_bytes([bytes[0], bytes[1]]) as usize;
        let nla_type = u16::from_ne_bytes([bytes[2], bytes[3]]) & NLA_TYPE_MASK;
        if nla_len < 4 || nla_len > bytes.len() {
            bytes = &[];
            return None;
        }
        let payload = &bytes[4..nla_len];
        let step = align4(nla_len).min(bytes.len());
        bytes = &bytes[step..];
        Some((nla_type, payload))
    })
}

fn iter_nlmsgs(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if bytes.len() < 16 {
            return None;
        }
        let msg_len = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let msg_type = u16::from_ne_bytes([bytes[4], bytes[5]]);
        if msg_len < 16 || msg_len > bytes.len() {
            bytes = &[];
            return None;
        }
        let payload = &bytes[16..msg_len];
        let step = align4(msg_len).min(bytes.len());
        bytes = &bytes[step..];
        Some((msg_type, payload))
    })
}

fn parse_ctrl_family_id(packet: &[u8]) -> Option<u16> {
    for (msg_type, payload) in iter_nlmsgs(packet) {
        if msg_type == NLMSG_ERROR || msg_type == NLMSG_NOOP || msg_type == NLMSG_DONE {
            continue;
        }
        if payload.len() < 4 {
            continue;
        }
        let attrs = &payload[4..];
        for (attr_type, attr_val) in iter_nlas(attrs) {
            if attr_type == CTRL_ATTR_FAMILY_ID && attr_val.len() >= 2 {
                return Some(u16::from_ne_bytes([attr_val[0], attr_val[1]]));
            }
        }
    }
    None
}

fn parse_wiphy_bands(bands_payload: &[u8], out: &mut Vec<WifiBand>) {
    for (band_idx, _) in iter_nlas(bands_payload) {
        let band = match band_idx {
            0 => Some(WifiBand::Band24Ghz),
            1 => Some(WifiBand::Band5Ghz),
            3 => Some(WifiBand::Band6Ghz),
            _ => None,
        };
        if let Some(b) = band {
            if !out.contains(&b) {
                out.push(b);
            }
        }
    }
}

/// 从一组 Netlink 响应报文中提取目标 wiphy 的接口组合与支持频段。
/// 返回是否收到 DONE/ERROR 终止包。无法归属到目标网卡的响应不参与能力判断。
fn extract_wiphy_from_packet(
    packet: &[u8],
    target_wiphy: u32,
    combos: &mut Vec<Nl80211InterfaceCombination>,
    bands: &mut Vec<WifiBand>,
) -> bool {
    let mut finished = false;
    for (msg_type, payload) in iter_nlmsgs(packet) {
        if msg_type == NLMSG_DONE || msg_type == NLMSG_ERROR {
            finished = true;
            continue;
        }
        if msg_type == NLMSG_NOOP || payload.len() < 4 {
            continue;
        }
        let attrs = &payload[4..];
        let mut msg_wiphy: Option<u32> = None;
        let mut combo_payload: Option<&[u8]> = None;
        let mut bands_payload: Option<&[u8]> = None;
        for (attr_type, attr_val) in iter_nlas(attrs) {
            match attr_type {
                NL80211_ATTR_WIPHY if attr_val.len() >= 4 => {
                    msg_wiphy = Some(u32::from_ne_bytes([
                        attr_val[0],
                        attr_val[1],
                        attr_val[2],
                        attr_val[3],
                    ]));
                }
                NL80211_ATTR_INTERFACE_COMBINATIONS => {
                    combo_payload = Some(attr_val);
                }
                NL80211_ATTR_WIPHY_BANDS => {
                    bands_payload = Some(attr_val);
                }
                _ => {}
            }
        }
        if msg_wiphy != Some(target_wiphy) {
            continue;
        }
        if let Some(raw) = combo_payload {
            combos.extend(parse_nl80211_interface_combinations(raw));
        }
        if let Some(raw) = bands_payload {
            parse_wiphy_bands(raw, bands);
        }
    }
    finished
}

fn query_nl80211_wiphy_combinations(
    wiphy_idx: u32,
) -> Option<(Vec<Nl80211InterfaceCombination>, Vec<WifiBand>)> {
    let socket = NetlinkSocket::open_generic()?;
    let mut ctrl_attrs = Vec::new();
    append_nla(&mut ctrl_attrs, CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
    let ctrl_req = build_genl_message(GENL_ID_CTRL, NLM_F_REQUEST, 1, CTRL_CMD_GETFAMILY, 1, &ctrl_attrs);
    if !socket.send(&ctrl_req) {
        return None;
    }
    let mut buf = vec![0u8; 32 * 1024];
    let n = socket.recv_into(&mut buf)?;
    let family_id = parse_ctrl_family_id(&buf[..n])?;

    let mut wiphy_attrs = Vec::new();
    append_nla(&mut wiphy_attrs, NL80211_ATTR_WIPHY, &wiphy_idx.to_ne_bytes());
    append_nla(&mut wiphy_attrs, NL80211_ATTR_SPLIT_WIPHY_DUMP, &[]);
    let wiphy_req = build_genl_message(
        family_id,
        NLM_F_REQUEST | NLM_F_DUMP,
        2,
        NL80211_CMD_GET_WIPHY,
        0,
        &wiphy_attrs,
    );
    if !socket.send(&wiphy_req) {
        return None;
    }

    let mut combos = Vec::new();
    let mut bands = Vec::new();
    for _ in 0..64 {
        let Some(received) = socket.recv_into(&mut buf) else {
            break;
        };
        if extract_wiphy_from_packet(&buf[..received], wiphy_idx, &mut combos, &mut bands) {
            break;
        }
    }
    Some((combos, bands))
}

fn concurrent_modes(
    combos: &[Nl80211InterfaceCombination],
    can_create_interface: bool,
    native_available: bool,
) -> (WifiConcurrencyCapabilities, Option<ClientMode>) {
    let caps = WifiConcurrencyCapabilities::from_linux_combinations(combos, can_create_interface, native_available);
    let mode = if caps.dual_sta.is_usable_for_concurrent() {
        Some(ClientMode::Managed)
    } else if caps.sta_gc.is_usable_for_concurrent() {
        Some(ClientMode::P2p)
    } else {
        None
    };
    (caps, mode)
}

/// 探测指定无线接口的并发能力与可用入组方式。无法确认所属物理网卡时禁用并发，
/// 避免将其他网卡的接口组合用于主网。`native_available` 表示独立 P2P Device 后端就绪。
pub(super) fn probe_concurrency_capabilities(
    iface: Option<&str>,
    can_create_interface: bool,
    native_available: bool,
) -> (WifiConcurrencyCapabilities, Option<ClientMode>) {
    let detected;
    let iface_name = match iface.filter(|s| !s.is_empty()) {
        Some(name) => name,
        None => {
            let Some(name) = find_primary_wireless_interface() else {
                return concurrent_modes(&[], can_create_interface, native_available);
            };
            detected = name;
            &detected
        }
    };
    let (vendor, vendor_id, device_id, bus_type, driver_version, os_version) =
        read_sysfs_hardware_identity(iface_name);
    let adapter_fingerprint =
        desensitized_adapter_fingerprint(vendor_id, device_id, bus_type, iface_name);

    let (combos, mut bands) = read_phy_index(iface_name)
        .and_then(query_nl80211_wiphy_combinations)
        .unwrap_or_default();
    let (caps, mode) = concurrent_modes(&combos, can_create_interface, native_available);

    if bands.is_empty() {
        if let Some(freq) = read_interface_frequency_mhz(iface_name) {
            if let Some(band) = WifiBand::from_frequency_mhz(freq) {
                bands.push(band);
            }
        }
    }

    (
        WifiConcurrencyCapabilities {
            vendor,
            vendor_id,
            device_id,
            bus_type,
            driver_version,
            os_version,
            adapter_fingerprint,
            bands,
            ..caps
        },
        mode,
    )
}

/// 解析 `/proc/net/route` 文本并选取 metric 最小的启用默认路由（`Destination == 00000000`）。
pub(super) fn parse_proc_net_route(content: &str) -> Option<RouteInfo> {
    let mut best: Option<RouteInfo> = None;
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let gw_hex = cols[2];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
        // RTF_UP = 0x1；仅匹配默认路由（目标网络为 00000000）。
        if dest != "00000000" || (flags & 0x1) == 0 {
            continue;
        }
        let gateway = u32::from_str_radix(gw_hex, 16)
            .ok()
            .filter(|&raw| raw != 0)
            .map(|raw| IpAddr::V4(Ipv4Addr::from(raw.to_ne_bytes())));
        let candidate = RouteInfo {
            interface: NetworkInterfaceId(iface.to_owned()),
            gateway,
            metric,
        };
        if best.as_ref().is_none_or(|cur| candidate.metric < cur.metric) {
            best = Some(candidate);
        }
    }
    best
}

fn read_default_route() -> Option<RouteInfo> {
    let content = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route(&content)
}

/// 采集当前 Linux 主无线网络快照（默认路由、本地 IPv4、工作频率与进程内脱敏网络指纹）。
pub(super) fn snapshot_primary_network(primary_iface: Option<&str>) -> Option<PrimaryNetworkSnapshot> {
    let iface = primary_iface
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(find_primary_wireless_interface)?;
    let state = query_interface_connection_state(&iface);
    let local_addresses: Vec<IpAddr> = crate::network::ipv4_interfaces()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.name == iface)
        .map(|entry| IpAddr::V4(entry.address))
        .collect();
    let default_route = read_default_route();
    let frequency_mhz = read_interface_frequency_mhz(&iface);
    let connected = state == WifiConnectionState::Connected
        || (state == WifiConnectionState::Unknown && !local_addresses.is_empty());
    let token = crate::network::preferred_lan_ssid().unwrap_or_default();
    let network_fingerprint = compute_network_fingerprint(&iface, &token);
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
        interface: NetworkInterfaceId(iface),
        network_fingerprint,
        local_addresses,
        default_route,
        frequency_mhz,
        connectivity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use interconnect_core::driver_api::wifi_p2p::CapabilityState::{Advertised, Unsupported};

    const STA: u32 = 1 << 2;
    const AP: u32 = 1 << 3;
    const CLIENT: u32 = 1 << 8;
    const GO: u32 = 1 << 9;
    const DEVICE: u32 = 1 << 10;

    fn native_combo() -> Nl80211InterfaceCombination {
        Nl80211InterfaceCombination {
            max_interfaces: 3,
            num_different_channels: 2,
            limits: vec![(1, STA), (1, CLIENT | GO), (1, DEVICE)],
        }
    }

    #[test]
    fn native_client_requires_backend_and_cannot_lend_mcc_to_ap() {
        let combos = [
            native_combo(),
            Nl80211InterfaceCombination {
                max_interfaces: 2,
                num_different_channels: 1,
                limits: vec![(1, STA), (1, AP)],
            },
        ];
        let (caps, mode) = concurrent_modes(&combos, true, false);
        assert_eq!(mode, None);
        assert_eq!(caps.sta_gc, Unsupported);
        assert_eq!(caps.sta_go, Advertised);
        assert_eq!(caps.max_concurrent_channels, Some(1));

        let (caps, mode) = concurrent_modes(&combos, true, true);
        assert_eq!(mode, Some(ClientMode::P2p));
        assert_eq!(caps.sta_gc, Advertised);
        assert_eq!(caps.dual_sta, Unsupported);
        assert_eq!(caps.sta_go, Advertised);
        assert_eq!(caps.same_channel, Advertised);
        assert_eq!(caps.multi_channel, Unsupported);
        assert_eq!(caps.max_concurrent_channels, Some(1));

        let (caps, mode) = concurrent_modes(&combos, false, true);
        assert_eq!(mode, Some(ClientMode::P2p));
        assert_eq!(caps.sta_go, Unsupported);
        assert_eq!(caps.multi_channel, Advertised);
        assert_eq!(caps.max_concurrent_channels, Some(2));
    }

    #[test]
    fn dual_managed_takes_priority_even_when_native_has_more_channels() {
        let combos = [
            native_combo(),
            Nl80211InterfaceCombination {
                max_interfaces: 2,
                num_different_channels: 1,
                limits: vec![(2, STA)],
            },
        ];
        for available in [false, true] {
            let (caps, mode) = concurrent_modes(&combos, true, available);
            assert_eq!(mode, Some(ClientMode::Managed));
            assert_eq!(caps.sta_gc, Advertised);
            assert_eq!(caps.dual_sta, Advertised);
            assert_eq!(caps.multi_channel, Unsupported);
            assert_eq!(caps.max_concurrent_channels, Some(1));
        }
        let (caps, mode) = concurrent_modes(&combos, false, false);
        assert_eq!(mode, None);
        assert_eq!(caps.sta_gc, Unsupported);
        let (caps, mode) = concurrent_modes(&combos, false, true);
        assert_eq!(mode, Some(ClientMode::P2p));
        assert_eq!(caps.dual_sta, Unsupported);
    }

    #[test]
    fn parse_proc_net_route_picks_lowest_metric_up_default_route() {
        // 192.0.2.1 在主机字节序下的十六进制表达
        let gw1 = u32::from_ne_bytes([192, 0, 2, 1]);
        let gw2 = u32::from_ne_bytes([198, 51, 100, 1]);
        let table = format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
             eth-test\t00000000\t{gw2:08X}\t0003\t0\t0\t600\t00000000\n\
             wlan-test\t00000000\t{gw1:08X}\t0003\t0\t0\t100\t00000000\n\
             wlan-down\t00000000\t{gw2:08X}\t0000\t0\t0\t10\t00000000\n\
             wlan-test\t000200C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\n"
        );
        let route = parse_proc_net_route(&table).expect("应解析出默认路由");
        assert_eq!(route.interface, NetworkInterfaceId("wlan-test".into()));
        assert_eq!(route.gateway, Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert_eq!(route.metric, 100);
    }

    #[test]
    fn parse_ctrl_family_id_extracts_nl80211_family() {
        let mut attrs = Vec::new();
        append_nla(&mut attrs, CTRL_ATTR_FAMILY_NAME, b"nl80211\0");
        append_nla(&mut attrs, CTRL_ATTR_FAMILY_ID, &29u16.to_ne_bytes());
        let pkt = build_genl_message(GENL_ID_CTRL, 0, 1, CTRL_CMD_GETFAMILY, 1, &attrs);
        assert_eq!(parse_ctrl_family_id(&pkt), Some(29));
    }

    #[test]
    fn parse_iw_link_and_info_frequency_handles_both_formats() {
        assert_eq!(
            parse_iw_link_frequency("Connected to 02:00:00:00:00:01\n\tfreq: 5745.0\n\tSSID: test\n"),
            Some(5745)
        );
        assert_eq!(
            parse_iw_info_frequency("Interface p2pgo0\n\ttype AP\n\tchannel 149 (5745 MHz), width: 80 MHz\n"),
            Some(5745)
        );
        assert_eq!(parse_iw_link_frequency("Not connected."), None);
    }

    #[test]
    fn frequency_to_band_and_channel_maps_24g_and_5g() {
        assert_eq!(frequency_to_band_and_channel(2437), Some(("bg", 6)));
        assert_eq!(frequency_to_band_and_channel(5745), Some(("a", 149)));
        assert_eq!(frequency_to_band_and_channel(0), None);
    }

    #[test]
    fn operstate_maps_up_down_and_unknown() {
        assert_eq!(parse_operstate("up\n"), WifiConnectionState::Connected);
        assert_eq!(parse_operstate("down"), WifiConnectionState::Disconnected);
        assert_eq!(parse_operstate("unknown"), WifiConnectionState::Unknown);
    }

    #[test]
    fn parse_iw_link_association_distinguishes_disconnected_and_connected_ssid() {
        assert_eq!(
            parse_iw_link_association("Not connected.\n"),
            Some((WifiConnectionState::Disconnected, None))
        );
        assert_eq!(
            parse_iw_link_association(
                "Connected to 02:00:00:00:00:01 (on wlan0)\n\tSSID: fixture-home\n\tfreq: 5745.0\n"
            ),
            Some((WifiConnectionState::Connected, Some("fixture-home".into())))
        );
    }
}
