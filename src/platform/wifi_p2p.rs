//! Wi-Fi Direct (P2P) 接入策略与平台分派。
//!
//! 协议层的事实：手机是 Group Owner（GO），我们在 `ServerQuery` 应答里声明
//! `can_be_client = true` 后，手机会用 `WifiP2pManager.createGroup()` 建组，并在
//! `LogiConnServerAvailableFrame.wifi_p2p_config` 里下发 `ssid` / `pwd` / `channel`
//! 与 `192.168.49.1` 上的 KCP 端口。因此客户端要做的事只有一件：**按普通
//! WPA2-PSK 站点加入那个 SSID**，然后在 P2P 网段上重开一条 KCP 会话。
//!
//! - Linux：`nmcli connection add/up`（NetworkManager）。
//! - Windows：`wlanapi.dll`（`WlanSetProfile` + `WlanConnect`），见
//!   [`crate::platform::wifi_p2p_windows`]。
//!
//! 本文件只保留平台无关部分：介质声明策略、`ServerQuery` 应答、加入结果记录、
//! 以及 P2P KCP 升级 worker。能否升级由 [`p2p_status`] 的探测结果决定——探测说
//! 不支持就绝不声明 medium 32，否则手机会先来问一次、再等自己的 ~15 秒超时。

use anyhow::Context;
#[cfg(target_os = "linux")]
use std::net::Ipv4Addr;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    LazyLock, Mutex,
};
use std::time::Duration;
use tracing::{debug, info, warn};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::P2pNmConnectionGuard;

/// 手机当 GO 时客户端的固定地址（Linux 路径手工配 IP 用）。
#[cfg(target_os = "linux")]
pub const DEFAULT_P2P_CLIENT_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 2);

/// 小米 `ConnectMediumType.WIFI_P2P`：手机据此把 MiShare 升级到 Wi-Fi Direct。
pub const P2P_MEDIUM_TYPE: u32 = 32;

/// 连接介质优先级：`MISHARE_P2P=auto|always|never`（默认 `auto`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum P2pPreference {
    /// 能加入 Wi-Fi Direct 组就接受手机的升级请求（默认）。
    Auto,
    /// 有可用后端时即使对端在局域网内也声明并接受 Wi-Fi Direct 升级。
    Always,
    /// 不声明或接受 P2P；若手机仍按缓存发起升级，回落时仍可能等待约 9–15 秒。
    Never,
}

pub fn p2p_preference() -> P2pPreference {
    match std::env::var("MISHARE_P2P").unwrap_or_default().trim() {
        v if v.eq_ignore_ascii_case("always") => P2pPreference::Always,
        v if v.eq_ignore_ascii_case("never") => P2pPreference::Never,
        _ => P2pPreference::Auto,
    }
}

/// 本机可用的 P2P 接入后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P2pBackend {
    /// Linux：NetworkManager 的 `nmcli`。
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    Nmcli,
    /// Windows：`wlanapi.dll` 的 profile + connect。
    WlanApi,
}

impl P2pBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nmcli => "nmcli",
            Self::WlanApi => "wlanapi",
        }
    }
}

/// 本平台在本机可实际使用的能力（不是“代码里存在”）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct P2pCapabilities {
    /// 后端可按普通 WPA2-PSK profile 发起关联；具体手机 GO 组仍可能拒绝。
    pub join_legacy_ap: bool,
    /// 能扫描 / 枚举可见网络（只用于诊断与日志）。
    pub discover_group: bool,
}

/// `Windows.Devices.WiFiDirect` 是否可枚举（仅诊断展示，不参与决策）。
///
/// 枚举要等系统的 P2P 发现周期（本机实测 5 s 以上），因此首次调用只在后台
/// 线程发起一次探测，未完成前返回 `false`——绝不能让快照路径等它。
pub fn winrt_p2p_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::winrt_p2p_supported()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Wi-Fi Direct 运行时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2pStatus {
    /// 本平台或本机硬件不具备接入能力（无无线网卡 / 射频关闭 / 无 nmcli）。
    Unsupported { reason: String },
    /// 后端与无线接口可用；不等于已验证能加入某一手机的 GO 组。
    Ready {
        backend: P2pBackend,
        interface: String,
        interface_guid: String,
        capabilities: P2pCapabilities,
    },
    /// 探测过程本身失败（区别于“不支持”）。
    Failed { error: String },
}

impl P2pStatus {
    /// 快照里的 `state` 字段。
    pub fn state_str(&self) -> &'static str {
        match self {
            Self::Unsupported { .. } => "unsupported",
            Self::Ready { .. } => "ready",
            Self::Failed { .. } => "failed",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Unsupported { reason } => reason,
            Self::Ready { .. } => "",
            Self::Failed { error } => error,
        }
    }

    pub fn backend(&self) -> Option<P2pBackend> {
        match self {
            Self::Ready { backend, .. } => Some(*backend),
            _ => None,
        }
    }

    pub fn interface(&self) -> &str {
        match self {
            Self::Ready { interface, .. } => interface,
            _ => "",
        }
    }

    pub fn interface_guid(&self) -> &str {
        match self {
            Self::Ready { interface_guid, .. } => interface_guid,
            _ => "",
        }
    }
}

/// 能力探测缓存：`(时间, 结果)`。手机建组、用户开关 Wi-Fi 都会改变结论，
/// 因此不能像以前那样一锤定音缓存到进程结束。
const P2P_STATUS_TTL: Duration = Duration::from_secs(60);
static P2P_STATUS: LazyLock<Mutex<Option<(std::time::Instant, P2pStatus)>>> =
    LazyLock::new(|| Mutex::new(None));

fn probe_p2p() -> P2pStatus {
    #[cfg(target_os = "linux")]
    {
        linux_probe()
    }
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::probe()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        P2pStatus::Unsupported {
            reason: "该平台没有 Wi-Fi Direct 接入实现".to_owned(),
        }
    }
}

/// 本机 P2P 能力（60 秒刷新一次）。
pub fn p2p_status() -> P2pStatus {
    let mut cache = match P2P_STATUS.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some((at, status)) = cache.as_ref() {
        if at.elapsed() < P2P_STATUS_TTL {
            return status.clone();
        }
    }
    let status = probe_p2p();
    match &status {
        P2pStatus::Ready {
            backend, interface, ..
        } => debug!(
            backend = backend.as_str(),
            interface,
            "Wi-Fi Direct capability probe: ready"
        ),
        P2pStatus::Unsupported { reason } => {
            debug!(reason, "Wi-Fi Direct capability probe: unsupported");
        }
        P2pStatus::Failed { error } => {
            warn!(error, "Wi-Fi Direct capability probe failed");
        }
    }
    *cache = Some((std::time::Instant::now(), status.clone()));
    status
}

#[cfg(target_os = "linux")]
fn linux_probe() -> P2pStatus {
    let available = std::process::Command::new("nmcli")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        return P2pStatus::Unsupported {
            reason: "未找到 nmcli（NetworkManager），无法加入 Wi-Fi Direct 组".to_owned(),
        };
    }
    let interface = std::fs::read_dir("/sys/class/net")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .find(|name| name.starts_with("wl") || name.starts_with("p2p"))
        .unwrap_or_default();
    if interface.is_empty() {
        return P2pStatus::Unsupported {
            reason: "未找到无线网卡（只有有线网络时无法加入 Wi-Fi Direct 组）".to_owned(),
        };
    }
    P2pStatus::Ready {
        backend: P2pBackend::Nmcli,
        interface,
        interface_guid: String::new(),
        capabilities: P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
        },
    }
}

/// 本平台是否真能加入对端的 Wi-Fi Direct 组。
///
/// 探测说不行就返回 `false`——继续声称支持 P2P 只会让手机白等自己的建组超时。
pub fn p2p_supported() -> bool {
    matches!(p2p_status(), P2pStatus::Ready { .. })
}

/// 是否应当在设备信息里声明 Wi-Fi P2P 介质（`network_infos` 里的 medium 32）。
///
/// 规则：
/// - `never`：从不声明。
/// - `always` / `auto`：只要本机具备可用的 P2P 接入后端（`p2p_supported()`）就声明。
///   设备级能力（`PhysicalDeviceInfo.wifi_capabilities` 与 `network_infos`）在物理 KCP
///   握手阶段即被手机端 `libmicontinuity.so` 缓存；手机端 `com.miui.mishare.connectivity`
///   （`J1/q.java`）在向电脑（`device_type = 4`，`pcmanager:miLyraShareTransfer`）发送文件时
///   固定调用 `p2pConnect()`（`connectMediumType = 32`）且无 WLAN 回退分支。若物理握手时因
///   同处局域网而剥离 P2P 能力位，手机侧 `ServerClientSelectorP2P::ExecuteByLocal` 会直接以
///   `status = 36018`（`p2p nego wifi capability not supported`）拒绝建链并显示「PC正忙」。
///   因此设备级能力必须如实反映平台 P2P 后端可用性，同网是否升级由各逻辑路由按服务类型决定。
pub fn p2p_advertise_medium() -> bool {
    p2p_advertise_medium_for(None)
}

/// 与 [`p2p_advertise_medium`] 相同，保留 `peer_on_lan` 参数以兼容现有调用点与日志诊断。
pub fn p2p_advertise_medium_for(peer_on_lan: Option<bool>) -> bool {
    let advertised = match p2p_preference() {
        P2pPreference::Never => false,
        P2pPreference::Always | P2pPreference::Auto => p2p_supported(),
    };
    static LAST: Mutex<Option<bool>> = Mutex::new(None);
    let changed = match LAST.lock() {
        Ok(mut last) => last.replace(advertised) != Some(advertised),
        Err(_) => false,
    };
    if changed {
        debug!(
            advertised,
            preference = ?p2p_preference(),
            peer_on_lan = ?peer_on_lan,
            lan_peer = lan_peer_visible(),
            lan_wifi = lan_wifi_connected(),
            "Wi-Fi Direct medium advertisement changed"
        );
    }
    advertised
}

/// 本机在 `PhysicalDeviceInfo.wifi_capabilities` 里声明的能力位。
///
/// P2P 那四位（`0x0060_0C00`）跟随 [`p2p_advertise_medium_for`]：当平台具备可用 P2P 后端且
/// 未显式禁用时合并为原生完整值 `0x0078_BCEF`，确保手机发起 `pcmanager:miLyraShareTransfer`
/// 时通过 `ServerClientSelectorP2P::ExecuteByLocal` 校验。
pub fn wifi_capabilities(peer_on_lan: Option<bool>) -> u32 {
    let base = crate::continuity::wire::netbus_frame::WIFI_CAPABILITIES_BASE;
    if p2p_advertise_medium_for(peer_on_lan) {
        base | crate::continuity::wire::netbus_frame::WIFI_CAPABILITIES_P2P_BITS
    } else {
        base
    }
}

/// 本机是否已经连在某个 Wi-Fi 热点上（P2P 直连组不算）。
///
/// `auto` 用它做“同网就直传”的判据：连着热点通常意味着手机和 PC 在同一网络。
/// 非 Windows 平台沿用旧行为（视为没连，保持声明）。
pub fn lan_wifi_connected() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::wlan_connected()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 局域网内最近可见的小米设备时间戳（毫秒）。`0` = 从未见过。
static LAST_LAN_PEER_MS: AtomicU64 = AtomicU64::new(0);
/// 判定窗口：mDNS/路由事件会持续刷新，2 分钟足够覆盖一次传输。
const LAN_PEER_WINDOW_MS: u64 = 120_000;

/// 记录“对端在本机局域网内”的证据（mDNS、BLE 下发的同网段端点、已认证 KCP 路由）。
pub fn note_lan_peer_visible() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    LAST_LAN_PEER_MS.store(now, Ordering::Relaxed);
}

/// 最近 2 分钟内是否确认过某台小米设备与本机在同一局域网。
///
/// 进程刚启动、还没收到任何 mDNS / BLE 端点时按“在同一局域网”处理（30 秒宽限）：
/// 新设备信息暂不声明 medium 32（优先走 WLAN），避免启动瞬间触发 P2P 等待；
/// 手机端已有缓存不受此策略控制。
pub fn lan_peer_visible() -> bool {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    let last = LAST_LAN_PEER_MS.load(Ordering::Relaxed);
    if last == 0 {
        return START.elapsed() < Duration::from_secs(30);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now.saturating_sub(last) < LAN_PEER_WINDOW_MS
}

/// 一次 P2P 加入尝试的结果分类（日志与诊断页共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum P2pJoinResult {
    Ok,
    /// 扫描窗口内没见过目标 SSID，且关联被拒。
    ScanMiss,
    /// 关联失败且 reason 指向口令/加密不匹配。
    AuthFailed,
    /// 关联阶段超时。
    ConnectTimeout,
    /// 关联成功但没等到 IPv4 地址（GO 没跑 DHCP）。
    NoDhcpLease,
    /// 其它失败或未分类。
    Aborted,
}

impl P2pJoinResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ScanMiss => "scan_miss",
            Self::AuthFailed => "auth_failed",
            Self::ConnectTimeout => "connect_timeout",
            Self::NoDhcpLease => "no_dhcp_lease",
            Self::Aborted => "aborted",
        }
    }
}

/// 带分类的加入失败，`connect_to_phone_p2p_group` 用它填诊断记录。
#[derive(Debug)]
pub struct P2pJoinError {
    pub result: P2pJoinResult,
    pub message: String,
}

impl P2pJoinError {
    pub fn new(result: P2pJoinResult, message: impl Into<String>) -> Self {
        Self {
            result,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for P2pJoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for P2pJoinError {}

/// 最近一次加入尝试的记录（进程内，不落盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct P2pJoinRecord {
    pub ssid: String,
    pub result: P2pJoinResult,
    pub elapsed_ms: u64,
    pub error: String,
    pub at_ms: u64,
}

static LAST_JOIN: LazyLock<Mutex<Option<P2pJoinRecord>>> = LazyLock::new(|| Mutex::new(None));
static JOIN_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static JOIN_FAILURES: AtomicU64 = AtomicU64::new(0);

/// 最近一次加入记录；从未尝试过时为 `None`。
pub fn last_join() -> Option<P2pJoinRecord> {
    LAST_JOIN.lock().ok().and_then(|slot| slot.clone())
}

/// `(尝试次数, 失败次数)`。
pub fn join_stats() -> (u64, u64) {
    (
        JOIN_ATTEMPTS.load(Ordering::Relaxed),
        JOIN_FAILURES.load(Ordering::Relaxed),
    )
}

static P2P_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 同一时刻只允许一条 P2P 关联。
///
/// 各平台均使用独立的临时 profile，但并发 worker 仍会争用同一无线网卡。
/// 拿到 token 才能加入，drop 时自动释放。
pub struct P2pSessionToken;

impl P2pSessionToken {
    /// 尝试取得唯一 P2P 会话令牌；已有会话时立即返回错误，不等待。
    pub fn acquire() -> anyhow::Result<Self> {
        if P2P_SESSION_ACTIVE.swap(true, Ordering::AcqRel) {
            anyhow::bail!("另一个 Wi-Fi Direct 会话正在进行，跳过本次升级");
        }
        Ok(Self)
    }
}

impl Drop for P2pSessionToken {
    /// 释放唯一 P2P 会话令牌，使后续关联尝试可以开始。
    fn drop(&mut self) {
        P2P_SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

fn record_join_started() {
    JOIN_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
}

fn record_join_finished(
    ssid: &str,
    started: std::time::Instant,
    result: P2pJoinResult,
    error: &str,
) {
    if result != P2pJoinResult::Ok {
        JOIN_FAILURES.fetch_add(1, Ordering::Relaxed);
    }
    let record = P2pJoinRecord {
        ssid: ssid.to_owned(),
        result,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        error: error.to_owned(),
        at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default(),
    };
    if let Ok(mut slot) = LAST_JOIN.lock() {
        *slot = Some(record);
    }
}

/// 仪器化的加入入口：记录耗时、结果与错误，再原样返回平台实现的结果。
fn connect_to_phone_p2p_group_recorded(
    cfg: &crate::continuity::wire::netbus_frame::WifiP2pConfig,
) -> anyhow::Result<(String, Option<JoinGuard>)> {
    let ssid = cfg.ssid.trim().to_owned();
    let started = std::time::Instant::now();
    record_join_started();
    let outcome = connect_to_phone_p2p_group_impl(cfg);
    match &outcome {
        Ok((local_ip, _)) => {
            info!(%ssid, %local_ip, elapsed_ms = started.elapsed().as_millis() as u64,
                "Joined phone's Wi-Fi Direct P2P Group Owner");
            record_join_finished(&ssid, started, P2pJoinResult::Ok, "");
        }
        Err(err) => {
            let result = err
                .downcast_ref::<P2pJoinError>()
                .map(|typed| typed.result)
                .unwrap_or(P2pJoinResult::Aborted);
            let message = format!("{err:#}");
            warn!(%ssid, result = result.as_str(), error = %message,
                "Failed to join phone's Wi-Fi Direct P2P Group Owner");
            record_join_finished(&ssid, started, result, &message);
        }
    }
    outcome
}

/// 组装对端可见的 `medium_types`：只有本平台具备接入后端、偏好允许且策略判定应升级时才置位
/// `WIFI_P2P`（32）。否则手机不会因本次声明而询问；如果手机仍按缓存发起升级，实际回落延迟
/// 取决于它收到的帧（实测约 9–15 秒）。
pub fn advertised_medium_types(base: u32) -> u32 {
    let base = base & !P2P_MEDIUM_TYPE;
    if p2p_advertise_medium() {
        base | P2P_MEDIUM_TYPE
    } else {
        base
    }
}

/// 设备在线码里要上报的介质列表：与 [`advertised_medium_types`] 同源，
/// 只有真能加入 P2P 组时才包含 `WIFI_P2P`（32），避免“介质没声明却上报在线”。
pub fn advertised_online_media() -> Vec<u32> {
    let mut media = vec![256, 128, 16384, 2];
    if p2p_advertise_medium() {
        media.push(P2P_MEDIUM_TYPE);
    }
    media
}

/// 是否应当向手机提供/接受通用业务（如剪贴板同步）的 Wi-Fi Direct 升级。
///
/// `peer_on_lan` 表示本次会话已证实在同一局域网内（见 [`addr_is_lan`]）。
/// 对于剪贴板等支持 WLAN 回退的通道，`Auto` 模式下同网保持 WLAN 以避免无意义切网；
/// 对于 `pcmanager:miLyraShareTransfer` 等手机端强制要求 P2P 的互传通道，应使用
/// [`p2p_upgrade_allowed_for_service`]。
pub fn p2p_upgrade_allowed(peer_on_lan: bool) -> bool {
    p2p_upgrade_allowed_for_service(false, peer_on_lan)
}

/// 按业务服务类型判定是否允许 Wi-Fi Direct 升级。
///
/// 手机端 `com.miui.mishare.connectivity`（`J1/q.java`）对电脑模式（`device_type = 4`，
/// `pcmanager:miLyraShareTransfer`）只发起 `p2pConnect()`（`connectMediumType = 32`），
/// 且 `onChannelCreateFailed` 中仅对 `com.miui.mishare.connectivity` 包名开放 `wlanConnect()`
/// 回退；若 PC 侧拒绝或忽略互传通道的 `ServerQuery`，手机会直接报错「PC正忙」。因此当
/// `is_mishare` 为真且本平台具备 P2P 能力时，即使对端已在局域网内也必须接受 P2P 升级。
pub fn p2p_upgrade_allowed_for_service(is_mishare: bool, peer_on_lan: bool) -> bool {
    if !p2p_supported() {
        return false;
    }
    match p2p_preference() {
        P2pPreference::Never => false,
        P2pPreference::Always => true,
        P2pPreference::Auto => is_mishare || !peer_on_lan,
    }
}

/// 该地址是否构成“对端已在局域网内”的证据：私有 IPv4、且不是 P2P 直连网段
/// `192.168.49.0/24`（手机当 GO 时的固定子网）。
pub fn addr_is_lan(addr: std::net::SocketAddr) -> bool {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let octets = ip.octets();
            let is_p2p_subnet = octets[0] == 192 && octets[1] == 168 && octets[2] == 49;
            ip.is_private() && !is_p2p_subnet && !ip.is_link_local()
        }
        std::net::IpAddr::V6(_) => false,
    }
}

/// 用当前 KCP 会话的对端地址判断对端是否已在局域网内。
pub fn session_peer_on_lan(session: &crate::continuity::wire::kcp::XiaomiKcpSession) -> bool {
    session.peer_addr().ok().is_some_and(addr_is_lan)
}

/// 应答手机的 `ServerQuery`。平台能加入 Wi-Fi Direct 时返回带客户端能力的应答；
/// 不能加入时返回 `None`——调用方此时**不要回任何 upgrade 帧**。
pub fn p2p_query_response(
    needed: bool,
    query: Option<&crate::continuity::wire::netbus_frame::LogiConnServerQueryFrame>,
    local_ip: &str,
    peer_on_lan: bool,
) -> Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame> {
    p2p_query_response_for_service(false, needed, query, local_ip, peer_on_lan)
}

/// 按业务服务类型应答手机的 `ServerQuery`（互传服务见 [`p2p_upgrade_allowed_for_service`]）。
pub fn p2p_query_response_for_service(
    is_mishare: bool,
    needed: bool,
    query: Option<&crate::continuity::wire::netbus_frame::LogiConnServerQueryFrame>,
    local_ip: &str,
    peer_on_lan: bool,
) -> Option<crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame> {
    if !needed {
        return None;
    }
    if p2p_upgrade_allowed_for_service(is_mishare, peer_on_lan) {
        Some(build_p2p_upgrade_reply_for_query(query, local_ip))
    } else {
        info!(
            is_mishare,
            peer_on_lan,
            supported = p2p_supported(),
            preference = ?p2p_preference(),
            "Ignoring Wi-Fi Direct upgrade request; phone will transfer over the WLAN path"
        );
        None
    }
}

/// Read the local wireless interface MAC and frequency in MHz; Windows uses the current BSS center frequency and returns `0` when it cannot be confirmed, while fallback platforms may report `2437`.
pub fn local_wifi_mac_and_freq() -> (String, u32) {
    #[cfg(target_os = "linux")]
    {
        linux_wifi_mac_and_freq()
    }
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::wifi_mac_and_freq()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        (String::new(), 2437)
    }
}

#[cfg(target_os = "linux")]
fn linux_wifi_mac_and_freq() -> (String, u32) {
    let mut wifi_mac = String::new();
    let mut wifi_iface = String::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("wl") || name.starts_with("p2p") {
                if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                    let trimmed = addr.trim().to_ascii_uppercase();
                    if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                        wifi_mac = trimmed;
                        wifi_iface = name;
                        break;
                    }
                }
            }
        }
    }
    let mut freq_mhz = 2437_u32;
    if !wifi_iface.is_empty() {
        if let Ok(out) = std::process::Command::new("iw")
            .args(["dev", &wifi_iface, "link"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("freq:") {
                    if let Some(tok) = rest.split_whitespace().next() {
                        if let Ok(parsed) = tok.parse::<f64>() {
                            let mhz = parsed as u32;
                            if mhz >= 2400 {
                                freq_mhz = mhz;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    (wifi_mac, freq_mhz)
}

/// Read the local Bluetooth controller MAC address in uppercase `"XX:XX:XX:XX:XX:XX"`.
pub fn local_bluetooth_mac() -> String {
    #[cfg(target_os = "linux")]
    {
        linux_bluetooth_mac()
    }
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::bluetooth_mac()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        String::new()
    }
}

#[cfg(target_os = "linux")]
fn linux_bluetooth_mac() -> String {
    if let Ok(entries) = std::fs::read_dir("/sys/class/bluetooth") {
        for entry in entries.flatten() {
            if let Ok(addr) = std::fs::read_to_string(entry.path().join("address")) {
                let trimmed = addr.trim().to_ascii_uppercase();
                if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                    return trimmed;
                }
            }
        }
    }
    if let Ok(out) = std::process::Command::new("bluetoothctl")
        .arg("list")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if parts.next() == Some("Controller") {
                if let Some(mac) = parts.next() {
                    if mac.len() == 17 && mac.chars().filter(|&c| c == ':').count() == 5 {
                        return mac.to_ascii_uppercase();
                    }
                }
            }
        }
    }
    String::new()
}

/// 为手机发起的 `WIFI_P2P (32)` 连接生成 `ServerQuery` 应答（`frame_type = 2`）。
/// 仅声明客户端能力，让手机的 `MediumUpgradeData::SelectServer` 选择手机作为
/// Wi-Fi Direct GO；随后手机通过 `ServerAvailable` 下发入组配置。
pub fn build_p2p_upgrade_reply_for_query(
    query: Option<&crate::continuity::wire::netbus_frame::LogiConnServerQueryFrame>,
    _local_ip: &str,
) -> crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
    let (wifi_mac, local_freq) = local_wifi_mac_and_freq();
    p2p_client_upgrade_reply(query, _local_ip, &wifi_mac, local_freq)
}

fn p2p_client_upgrade_reply(
    query: Option<&crate::continuity::wire::netbus_frame::LogiConnServerQueryFrame>,
    _local_ip: &str,
    wifi_mac: &str,
    local_freq: u32,
) -> crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
    use crate::continuity::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
        LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    };
    let peer_freq = query
        .and_then(|q| q.client_config.as_ref())
        .map(|c| c.frequency)
        .filter(|&f| f >= 2400)
        .unwrap_or(local_freq);
    let role_select_type = query.map(|q| q.role_select_type).unwrap_or(0);
    // mi_connect_service 6.0.456.10 的 P2pRolePairInfo::ToString 与
    // ConnMediumsProtocol::ConvertToPb 确认字段 5..8 是网卡类型和链路传输模式。
    // 当前后端仅能加入手机的 GO，使用单网卡 GC:GO 配置（0/1），不声明建组能力。
    let p2p_role_pair = query.and_then(|q| q.p2p_role_pair.as_ref()).map(|peer| {
        LogiConnQueryP2pRolePairFrame {
            medium_type: 32,
            sub_medium_type: 32,
            role_pairs: peer.role_pairs.iter()
                .filter(|role| role.role_pair_type == 1 && role.can_be_server)
                .map(|role| LogiConnP2pRolePairInfo {
                    role_pair_type: 1, // 原生 gc:go 角色组合
                    priority: role.priority,
                    can_be_client: true,
                    can_be_server: false,
                    client_network_card_type: 0,
                    client_link_trans_mode: 1,
                    server_network_card_type: 0,
                    server_link_trans_mode: 1,
                })
                .collect(),
        }
    });

    LogiConnUpgradeFrame {
        frame_type: 2, // ServerQuery 应答，携带客户端能力与角色偏好
        server_available: None,
        server_query: Some(LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: peer_freq,
                band_or_cap: wifi_capabilities(Some(false)),
                mac_addr: wifi_mac.to_owned(),
                // tag 5 是原生 WLAN 配置数据；没有平台数据时留空，不能填入 IPv4 地址。
                wlan_info: String::new(),
            }),
            can_be_client: true,
            can_be_server: Some(false),
            role_select_type,
            p2p_role_pair,
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

/// Build a `LogiConnUpgradeFrame` representing a `ServerQuery` (`frame_type = 2`)
/// to request the peer (phone) to act as Group Owner (GO) for a Wi-Fi P2P connection.
pub fn build_p2p_upgrade_query_frame() -> crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame
{
    use crate::continuity::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnP2pRolePairInfo, LogiConnQueryP2pRolePairFrame,
        LogiConnServerQueryFrame, LogiConnUpgradeFrame,
    };
    let (wifi_mac, local_freq) = local_wifi_mac_and_freq();
    LogiConnUpgradeFrame {
        frame_type: 2, // ServerQuery (1 = ServerAvailable, 2 = ServerQuery, 3 = ClientIntro, 4 = ClientIntroAck)
        server_available: None,
        server_query: Some(LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: local_freq,
                band_or_cap: wifi_capabilities(Some(false)),
                mac_addr: wifi_mac,
                wlan_info: String::new(),
            }),
            can_be_client: true,
            can_be_server: Some(false),
            role_select_type: 1,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame {
                medium_type: 32,
                sub_medium_type: 32,
                role_pairs: vec![LogiConnP2pRolePairInfo {
                    role_pair_type: 1,
                    priority: 100,
                    can_be_client: true,
                    can_be_server: false,
                    client_network_card_type: 0,
                    client_link_trans_mode: 1,
                    server_network_card_type: 0,
                    server_link_trans_mode: 1,
                }],
            }),
        }),
        client_introduction: None,
        client_introduction_ack: None,
    }
}

/// 加入 P2P 组后负责恢复原网络状态的守卫；各平台实现不同。
#[cfg(target_os = "linux")]
pub type JoinGuard = P2pNmConnectionGuard;
#[cfg(target_os = "windows")]
pub type JoinGuard = crate::platform::wifi_p2p_windows::P2pWlanGuard;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[derive(Debug)]
pub struct JoinGuard;

/// Connect to the phone's Wi-Fi Direct Group Owner (`DIRECT-xx-...`) advertised in `WifiP2pConfig`.
/// Returns `(local_p2p_ip, join guard)`.
pub fn connect_to_phone_p2p_group(
    p2p_cfg: &crate::continuity::wire::netbus_frame::WifiP2pConfig,
) -> anyhow::Result<(String, Option<JoinGuard>)> {
    connect_to_phone_p2p_group_recorded(p2p_cfg)
}

fn connect_to_phone_p2p_group_impl(
    p2p_cfg: &crate::continuity::wire::netbus_frame::WifiP2pConfig,
) -> anyhow::Result<(String, Option<JoinGuard>)> {
    #[cfg(target_os = "linux")]
    {
        linux::connect(p2p_cfg).map(|(local_ip, guard)| (local_ip, Some(guard)))
    }
    #[cfg(target_os = "windows")]
    {
        crate::platform::wifi_p2p_windows::join(p2p_cfg)
            .map(|(local_ip, guard)| (local_ip, Some(guard)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = p2p_cfg;
        anyhow::bail!("Wi-Fi Direct is not implemented on this platform")
    }
}

static PENDING_P2P_CHANNEL_SERVERS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            u32,
            crate::continuity::channel_rpc::UniversalClipboardChannelServer,
        >,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static FAILED_P2P_CHANNEL_SERVERS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<
            u32,
            (std::time::Instant, crate::continuity::channel_rpc::UniversalClipboardChannelServer),
        >,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 保存尚未在 P2P 上打开的剪贴板服务端，供原 WLAN 路由接管。
fn remember_failed_p2p_channel_server(
    logi_conn_id: u32,
    server: crate::continuity::channel_rpc::UniversalClipboardChannelServer,
) {
    let mut failed = FAILED_P2P_CHANNEL_SERVERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    failed.retain(|_, (created, _)| created.elapsed() < Duration::from_secs(30));
    failed.insert(logi_conn_id, (std::time::Instant::now(), server));
}

/// 取出 P2P 建链失败的剪贴板服务端；没有失败项或已过期时返回 `None`。
pub fn take_failed_p2p_channel_server(
    logi_conn_id: u32,
) -> Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer> {
    let mut failed = FAILED_P2P_CHANNEL_SERVERS.lock().ok()?;
    failed.retain(|_, (created, _)| created.elapsed() < Duration::from_secs(30));
    failed.remove(&logi_conn_id).map(|(_, server)| server)
}

/// Record the `UniversalClipboardChannelServer` initialized from `LogiConnRequestFrame.private_data`
/// for a pending P2P logical connection so `spawn_p2p_client_upgrade_worker` can open the data port
/// once the subsequent `LogiConnServerAvailableFrame` arrives.
pub fn register_pending_p2p_channel_server(
    logi_conn_id: u32,
    private_data: &[u8],
    service_name: &str,
) {
    if private_data.is_empty() {
        return;
    }
    let is_mishare = service_name.contains("Share")
        || service_name.contains("share")
        || service_name.contains("pcmanager")
        || service_name.contains("Transfer")
        || service_name.contains("00270525");
    if let Ok(srv) =
        crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_connection_private_data_for_service(
            private_data,
            is_mishare,
        )
    {
        if let Ok(mut map) = PENDING_P2P_CHANNEL_SERVERS.lock() {
            map.insert(logi_conn_id, srv);
        }
    }
}

pub fn take_pending_p2p_channel_server(
    logi_conn_id: u32,
) -> Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer> {
    PENDING_P2P_CHANNEL_SERVERS
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&logi_conn_id))
}

/// Spawn a background worker that connects to the phone's Wi-Fi Direct P2P Group Owner
/// (`LogiConnServerAvailableFrame`), establishes the P2P KCP session (`192.168.49.1:port`),
/// exchanges `LogiConnClientIntroductionFrame` -> `LogiConnClientIntroductionAckFrame`,
/// opens the MiShare `UniversalClipboardChannelServer` (`ResponseOfPeerPort`), and keeps
/// the P2P link alive until the file transfer completes.
#[allow(clippy::too_many_arguments)]
pub fn spawn_p2p_client_upgrade_worker(
    available: crate::continuity::wire::netbus_frame::LogiConnServerAvailableFrame,
    local_id: u8,
    peer_id: u8,
    logi_conn_id: u32,
    p2p_allowed: bool,
    local_short_id: String,
    _local_did: String,
    local_device_name: String,
    account_uid: String,
    keys: crate::continuity::auth::d2d_cipher::DirectionalD2dKeys,
    channel_server: Option<crate::continuity::channel_rpc::UniversalClipboardChannelServer>,
    outbound_clipboards: crate::continuity::channel_rpc::OutboundClipboardHistory,
) {
    let channel_server_slot = std::sync::Arc::new(Mutex::new(channel_server));
    if !p2p_allowed || !p2p_supported() {
        if let Some(server) = channel_server_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            remember_failed_p2p_channel_server(logi_conn_id, server);
        } else {
            let _ = take_pending_p2p_channel_server(logi_conn_id);
        }
        warn!(
            logi_conn_id,
            p2p_allowed,
            "Wi-Fi Direct upgrade unavailable or disabled; falling back to the existing WLAN route"
        );
        return;
    }
    let worker_server_slot = std::sync::Arc::clone(&channel_server_slot);
    let thread_result = std::thread::Builder::new()
        .name(format!("xiaomi-p2p-upg-{logi_conn_id}"))
        .spawn(move || {
            let mut channel_server = worker_server_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let res = (|| -> anyhow::Result<()> {
                let server_cfg = available
                    .server_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing server_config"))?;
                let p2p_cfg = server_cfg
                    .wifi_p2p_config
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("ServerAvailable missing wifi_p2p_config"))?;
                let kcp_srv = p2p_cfg
                    .kcp_server
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("WifiP2pConfig missing kcp_server"))?;
                let remote_ip: std::net::IpAddr = kcp_srv
                    .ip_addr
                    .trim()
                    .parse()
                    .context("parse P2P KCP server IP")?;
                let remote_port = u16::try_from(kcp_srv.port).context("invalid P2P KCP port")?;
                let remote_addr = std::net::SocketAddr::new(remote_ip, remote_port);

                // 诊断：先看看手机是否以 Wi-Fi Direct 设备身份出现在本机附近。
                // 只有它是 P2P 设备时，未来才可能用 WinRT P2P（独立虚拟网卡、与原 AP
                // 并发）代替“切走当前 Wi-Fi 的 profile 关联”。
                #[cfg(target_os = "windows")]
                crate::platform::wifi_p2p_windows::spawn_p2p_device_watch(
                    "before-legacy-join",
                    Duration::from_secs(12),
                );

                let (local_p2p_ip, _nm_guard) = connect_to_phone_p2p_group(p2p_cfg)?;
                let (wifi_mac, _) = local_wifi_mac_and_freq();

                // Connect KCP session to phone's P2P GO KCP server (192.168.49.1:port)
                let mut session = {
                    let mut last_err = None;
                    let mut connected = None;
                    for _ in 0..20 {
                        match crate::continuity::wire::kcp::XiaomiKcpSession::connect(remote_addr) {
                            Ok(s) => {
                                connected = Some(s);
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                std::thread::sleep(Duration::from_millis(250));
                            }
                        }
                    }
                    connected.ok_or_else(|| {
                        last_err.unwrap_or_else(|| anyhow::anyhow!("P2P KCP connect failed"))
                    })?
                };

                // 1. Send PhysConnSyncDeviceInfoRequestFrame on P2P KCP session
                let uid_hash_hex = if !account_uid.is_empty() {
                    hex::encode_upper(crate::continuity::identity::profile::account_hash_for_uid(
                        &account_uid,
                    ))
                } else {
                    String::new()
                };
                let phys_req =
                    crate::continuity::wire::netbus_frame::PhysConnSyncDeviceInfoRequestFrame {
                        timestamp_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(1),
                        device_info: Some(crate::continuity::wire::netbus_frame::DeviceInfo {
                            field1_unknown: 0,
                            device_id: local_short_id.clone(),
                            has_temp_device_id: !uid_hash_hex.is_empty(),
                            temp_device_id: uid_hash_hex,
                            device_type: 4,
                            device_name: local_device_name.clone(),
                            field7_unknown: 0,
                            field8_unknown: String::new(),
                            group_id: 0,
                            wifi_capabilities: Some(
                                crate::continuity::wire::netbus_frame::WifiCapabilites {
                                    value: wifi_capabilities(Some(false)),
                                },
                            ),
                            field11_unknown: None,
                            field12_unknown: None,
                            field13_unknown: 0,
                            field14_unknown: 0,
                            field15_unknown: String::new(),
                            field16_unknown: String::new(),
                        }),
                        local_medium_type: 32,
                        conn_private_data: Vec::new(),
                        request_medium_group: 32,
                        network_infos: vec![crate::continuity::wire::netbus_frame::NetworkInfo {
                            medium_type: 32,
                            state: 0,
                            connected: true,
                            is_owner: Some(crate::continuity::wire::netbus_frame::OptionalBool {
                                value: false,
                            }),
                        }],
                        ext_options: Some(
                            crate::continuity::wire::netbus_frame::PhysConnExtOptions {
                                exclusive_conn: Some(
                                    crate::continuity::wire::netbus_frame::OptionalBool {
                                        value: false,
                                    },
                                ),
                            },
                        ),
                    };
                let phys_frame =
                    crate::continuity::wire::netbus_frame::build_miconnect_physical_sync_request(
                        1, phys_req,
                    )?;
                let phys_pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                    &phys_frame,
                )?;
                session.send_message(&phys_pkt)?;

                // Wait up to 4s for PhysConnSyncDeviceInfoResponseFrame
                let phys_deadline = std::time::Instant::now() + Duration::from_secs(4);
                while std::time::Instant::now() < phys_deadline {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(250)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL
                            {
                                break;
                            }
                        }
                    }
                }

                // 2. Send LogiConnUpgradeFrame (frame_type = 3, ClientIntroduction)
                let intro_upgrade =
                    crate::continuity::wire::netbus_frame::LogiConnUpgradeFrame {
                        frame_type: 3, // ClientIntroduction
                        server_available: None,
                        server_query: None,
                        client_introduction: Some(
                            crate::continuity::wire::netbus_frame::LogiConnClientIntroductionFrame {
                                device_id: local_short_id.clone(),
                                private_data: Vec::new(),
                                need_ack: true,
                                ip_addr: local_p2p_ip.clone(),
                                client_config: Some(
                                    crate::continuity::wire::netbus_frame::ConnectMediumClientConfig {
                                        medium_type: 32,
                                        frequency: p2p_cfg.channel,
                                        band_or_cap: wifi_capabilities(Some(false)),
                                        mac_addr: wifi_mac.clone(),
                                        wlan_info: String::new(),
                                    },
                                ),
                            },
                        ),
                        client_introduction_ack: None,
                    };
                let intro_inner =
                    crate::continuity::wire::netbus_frame::upgrade_inner_frame(intro_upgrade);
                let outer =
                    crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(
                        local_id,
                        0,
                        logi_conn_id,
                        &intro_inner,
                        Some(&keys),
                    )?;
                let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                    crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                    &outer,
                )?;
                session.send_message(&pkt)?;
                info!(
                    logi_conn_id,
                    %remote_addr,
                    %local_p2p_ip,
                    "Sent P2P ClientIntroduction on upgraded KCP session"
                );

                // Wait briefly for ClientIntroductionAck, learn phone's local_id on P2P link
                let mut peer_id_on_p2p = 0_u8;
                let ack_deadline = std::time::Instant::now() + Duration::from_millis(1500);
                while std::time::Instant::now() < ack_deadline {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(150)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            if tp.data_type
                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL
                            {
                                if let Ok(mc) = crate::continuity::wire::netbus_frame::decode_miconnect_frame(tp.payload) {
                                    if let Some(v0) = mc.frame_v0 {
                                        for l in &v0.logi_conn_frames {
                                            if l.logi_conn_id == logi_conn_id && l.local_id != 0 {
                                                peer_id_on_p2p = l.local_id as u8;
                                            }
                                        }
                                    }
                                }
                                info!(logi_conn_id, peer_id_on_p2p, "Received ClientIntroductionAck on P2P KCP session");
                                break;
                            }
                        }
                    }
                }
                if peer_id_on_p2p == 0 {
                    peer_id_on_p2p = peer_id.max(1);
                }

                let mut active_channel_server = channel_server
                    .take()
                    .or_else(|| take_pending_p2p_channel_server(logi_conn_id));
                let is_primary_mishare = active_channel_server
                    .as_ref()
                    .is_none_or(|s| s.is_mishare);
                if let Some(srv) = &mut active_channel_server {
                    let open_resp = srv.open_response()?;
                    let connected =
                        crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                            peer_id_on_p2p, &open_resp, &keys,
                        )?;
                    let pkt = crate::continuity::wire::trans_packet::encode_trans_packet(
                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                        &connected,
                    )?;
                    session.send_message(&pkt)?;
                    srv.start_socket_worker(outbound_clipboards.clone())?;
                    info!(logi_conn_id, "Sent MiShare ResponseOfPeerPort over P2P KCP session");
                }
                let local_group_cred =
                    crate::continuity::identity::bootstrap::load_enrolled_identity(
                        &crate::paths::default_data_directory(),
                    )
                    .ok()
                    .and_then(|id| {
                        crate::continuity::wire::sync_frame::build_same_account_certificate_credential(&id).ok()
                    })
                    .map(|cred| {
                        use prost::Message as _;
                        crate::continuity::wire::sync_frame::TrustedGroupInfoFrame {
                            trusted_types:
                                crate::continuity::wire::sync_frame::SAME_ACCOUNT_TRUSTED_TYPE,
                            same_account_credential: cred,
                            ..Default::default()
                        }
                        .encode_to_vec()
                    });
                let mut next_sec_local_id = local_id.saturating_add(1).max(2);
                // 互传会话按逻辑/业务空闲存活，收到主路由 Disconnect 立即退出并恢复原 Wi-Fi；
                // 妙享投屏（`!is_primary_mishare` 或存在活跃投屏窗口）期间音视频与控制包走独立端口，
                // 物理保活帧同样续期 `idle_deadline`，防止投屏 15 秒后误拆 P2P 网卡。
                const P2P_IDLE_TIMEOUT: Duration = Duration::from_secs(35);
                const P2P_MAX_SESSION: Duration = Duration::from_secs(30 * 60);
                let session_started = std::time::Instant::now();
                let mut idle_deadline = session_started + P2P_IDLE_TIMEOUT;
                'keep_alive: while std::time::Instant::now() < idle_deadline
                    && session_started.elapsed() < P2P_MAX_SESSION
                {
                    if let Ok(msg) = session.receive_message(Duration::from_millis(250)) {
                        if let Ok(tp) =
                            crate::continuity::wire::trans_packet::decode_trans_packet(&msg)
                        {
                            match tp.data_type {
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL => {
                                    if let Ok(mc) = crate::continuity::wire::netbus_frame::decode_miconnect_frame(tp.payload) {
                                        if let Some(v0) = &mc.frame_v0 {
                                            if let Some(phys) = &v0.phys_conn_frame {
                                                if let Some(crate::continuity::wire::netbus_frame::phys_conn_frame::Frame::KeepAliveRequest(req)) = &phys.frame {
                                                    if !is_primary_mishare
                                                        || crate::runtime::plugins::plugin_host()
                                                            .is_some_and(|h| {
                                                                h.cast.is_active()
                                                                    || !h
                                                                        .mirror_cast
                                                                        .sessions_snapshot()
                                                                        .is_empty()
                                                            })
                                                    {
                                                        idle_deadline = std::time::Instant::now()
                                                            + P2P_IDLE_TIMEOUT;
                                                    }
                                                    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                                                    if let Ok(resp_frame) = crate::continuity::wire::netbus_frame::build_miconnect_physical_keep_alive_response(req, now_ms) {
                                                        if let Ok(resp_pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                            crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_PHYSICAL_PROTOCOL,
                                                            &resp_frame,
                                                        ) {
                                                            let _ = session.send_message(&resp_pkt);
                                                            debug!(logi_conn_id, "Responded to phone P2P physical keepalive");
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL => {
                                    idle_deadline = std::time::Instant::now() + P2P_IDLE_TIMEOUT;
                                    if let Ok(mc) =
                                        crate::continuity::wire::netbus_frame::decode_miconnect_frame(
                                            tp.payload,
                                        )
                                    {
                                        if let Some(v0) = &mc.frame_v0 {
                                            for logi in &v0.logi_conn_frames {
                                                let cur_logi_id = logi.logi_conn_id;
                                                let peer_logi_id = logi.local_id as u8;
                                                if cur_logi_id == logi_conn_id && peer_logi_id != 0 {
                                                    peer_id_on_p2p = peer_logi_id;
                                                }
                                                if let Ok(in_f) = crate::continuity::wire::logical_channel::decode_protocol_logical_frame(logi, Some(&keys)) {
                                                    match &in_f.frame {
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::SyncInfo(si)) => {
                                                            let sec_local_id = next_sec_local_id;
                                                            next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                            if next_sec_local_id == local_id {
                                                                next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                            }
                                                            if let Some(cred) = local_group_cred.as_deref() {
                                                                if let Ok(recip) = crate::continuity::session::shared_routes::encode_quick_reciprocal_sync_info(
                                                                    sec_local_id,
                                                                    peer_logi_id,
                                                                    cur_logi_id,
                                                                    &account_uid,
                                                                    &si.service_name,
                                                                    si.device_key.max(1),
                                                                    cred,
                                                                    &keys,
                                                                    si.timeout,
                                                                    si.trust_level,
                                                                ) {
                                                                    if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                                        crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                                                                        &recip,
                                                                    ) {
                                                                        let _ = session.send_message(&pkt);
                                                                    }
                                                                }
                                                            }
                                                            let mut req_priv = Vec::new();
                                                            let mut svc_name = si.service_name.clone();
                                                            if let Ok(pt) = keys.open_inbound(&si.field8_unknown) {
                                                                if let Ok(emb) = crate::continuity::wire::netbus_frame::decode_logi_conn_inner_frame(&pt) {
                                                                    if let Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Request(req)) = emb.frame {
                                                                        req_priv = req.private_data;
                                                                        svc_name = req.service_name;
                                                                    }
                                                                }
                                                            }
                                                            let is_mishare = svc_name.contains("Share") || svc_name.contains("share") || svc_name.contains("Transfer");
                                                            let resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                                crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                                    status: 0,
                                                                    private_data: Vec::new(),
                                                                    field3_enabled: true,
                                                                    tunnel_capacity: None,
                                                                    description: String::new(),
                                                                }
                                                            );
                                                            if let Ok(outer) = crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(sec_local_id, peer_logi_id, cur_logi_id, &resp, Some(&keys)) {
                                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                                    let _ = session.send_message(&pkt);
                                                                }
                                                            }
                                                            if !req_priv.is_empty() {
                                                                if let Ok(mut srv) = crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_connection_private_data_for_service(&req_priv, is_mishare) {
                                                                    if let Ok(open_resp) = srv.open_response() {
                                                                        if let Ok(connected) = crate::continuity::wire::logical_channel::encode_connected_payload_v2(peer_logi_id, &open_resp, &keys) {
                                                                            if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected) {
                                                                                let _ = session.send_message(&pkt);
                                                                            }
                                                                        }
                                                                        let _ = srv.start_socket_worker(outbound_clipboards.clone());
                                                                        if is_primary_mishare {
                                                                            active_channel_server = Some(srv);
                                                                        }
                                                                        info!(cur_logi_id, sec_local_id, svc = %svc_name, "Accepted secondary P2P SyncInfo route and started socket channel");
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Request(req)) => {
                                                            let route_lid = if cur_logi_id == logi_conn_id {
                                                                local_id
                                                            } else {
                                                                let id = next_sec_local_id;
                                                                next_sec_local_id = next_sec_local_id.wrapping_add(1).max(2);
                                                                id
                                                            };
                                                            let is_mishare = req.service_name.contains("Share")
                                                                || req.service_name.contains("share")
                                                                || req.service_name.contains("Transfer")
                                                                || req.service_name.is_empty();
                                                            let resp = crate::continuity::wire::netbus_frame::response_inner_frame(
                                                                crate::continuity::wire::netbus_frame::LogiConnResponseFrame {
                                                                    status: 0,
                                                                    private_data: Vec::new(),
                                                                    field3_enabled: true,
                                                                    tunnel_capacity: None,
                                                                    description: String::new(),
                                                                }
                                                            );
                                                            if let Ok(outer) = crate::continuity::wire::logical_channel::encode_protocol_miconnect_frame(route_lid, peer_logi_id, cur_logi_id, &resp, Some(&keys)) {
                                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PROTOCOL, &outer) {
                                                                    let _ = session.send_message(&pkt);
                                                                }
                                                            }
                                                            if !req.private_data.is_empty() {
                                                                if let Ok(mut srv) = crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_connection_private_data_for_service(&req.private_data, is_mishare) {
                                                                    if let Ok(open_resp) = srv.open_response() {
                                                                        if let Ok(connected) = crate::continuity::wire::logical_channel::encode_connected_payload_v2(peer_logi_id, &open_resp, &keys) {
                                                                            if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2, &connected) {
                                                                                let _ = session.send_message(&pkt);
                                                                            }
                                                                        }
                                                                        let _ = srv.start_socket_worker(outbound_clipboards.clone());
                                                                        if is_primary_mishare {
                                                                            active_channel_server = Some(srv);
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            info!(cur_logi_id, "Accepted P2P Request frame from phone");
                                                        }
                                                        Some(crate::continuity::wire::netbus_frame::logi_conn_inner_frame::Frame::Disconnect(_)) => {
                                                            if cur_logi_id == logi_conn_id || cur_logi_id == 0 {
                                                                info!(cur_logi_id, "Phone closed primary P2P logical route");
                                                                break 'keep_alive;
                                                            }
                                                            info!(
                                                                cur_logi_id,
                                                                primary = logi_conn_id,
                                                                "Phone closed secondary P2P logical route; keeping primary P2P session alive"
                                                            );
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                | crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2 => {
                                    idle_deadline = std::time::Instant::now() + P2P_IDLE_TIMEOUT;
                                    let decoded = if tp.data_type
                                        == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                    {
                                        crate::continuity::wire::logical_channel::decode_connected_payload(
                                            tp.payload,
                                            &keys,
                                        )
                                    } else {
                                        crate::continuity::wire::logical_channel::decode_connected_raw_payload_v2(
                                            tp.payload,
                                            &keys,
                                        )
                                        .or_else(|_| {
                                            crate::continuity::wire::logical_channel::decode_connected_payload_v2(
                                                tp.payload,
                                                &keys,
                                            )
                                        })
                                    };
                                    if let Ok((_dest, plaintext)) = decoded {
                                        let send_payload = |session: &mut crate::continuity::wire::kcp::XiaomiKcpSession, body: &[u8]| {
                                            let encoded = if tp.data_type
                                                == crate::continuity::wire::netbus_frame::TRANS_DATA_TYPE_LOGICAL_PAYLOAD
                                            {
                                                crate::continuity::wire::logical_channel::encode_connected_payload(
                                                    peer_id_on_p2p,
                                                    body,
                                                    &keys,
                                                )
                                            } else {
                                                crate::continuity::wire::logical_channel::encode_connected_payload_v2(
                                                    peer_id_on_p2p,
                                                    body,
                                                    &keys,
                                                )
                                            };
                                            if let Ok(connected) = encoded {
                                                if let Ok(pkt) = crate::continuity::wire::trans_packet::encode_trans_packet(
                                                    tp.data_type,
                                                    &connected,
                                                ) {
                                                    let _ = session.send_message(&pkt);
                                                }
                                            }
                                        };
                                        if let Ok(Some(mut new_server)) =
                                            crate::continuity::channel_rpc::UniversalClipboardChannelServer::from_channel_protocol_request(
                                                &plaintext,
                                                true,
                                            )
                                        {
                                            if let Ok(open_resp) = new_server.open_response() {
                                                send_payload(&mut session, &open_resp);
                                                let _ = new_server.start_socket_worker(outbound_clipboards.clone());
                                                info!(
                                                    logi_conn_id,
                                                    "Opened MiShare channel server from P2P ChannelProtocol request"
                                                );
                                            }
                                            active_channel_server = Some(new_server);
                                            continue;
                                        }
                                        let (payload_to_handle, is_proxy_external_data) =
                                            if let Some(inner_pt) = active_channel_server
                                                .as_ref()
                                                .and_then(|s| s.decode_external_data(&plaintext))
                                            {
                                                (inner_pt, true)
                                            } else {
                                                (plaintext, false)
                                            };
                                        if let Some(resp) =
                                            crate::continuity::channel_rpc::handle_mishare_business_payload(
                                                &payload_to_handle,
                                            )
                                        {
                                            if is_proxy_external_data {
                                                if let Some(srv) = &active_channel_server {
                                                    if let Ok(packets) = srv.encode_external_data_packets(&resp) {
                                                        for pkt_body in packets {
                                                            send_payload(&mut session, &pkt_body);
                                                        }
                                                        continue;
                                                    }
                                                }
                                            }
                                            send_payload(&mut session, &resp);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(err) = res {
                if let Some(server) = channel_server.take() {
                    remember_failed_p2p_channel_server(logi_conn_id, server);
                } else {
                    let _ = take_pending_p2p_channel_server(logi_conn_id);
                }
                warn!(logi_conn_id, ?err, "P2P client upgrade worker failed");
            }
        });
    if let Err(error) = thread_result {
        if let Some(server) = channel_server_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            remember_failed_p2p_channel_server(logi_conn_id, server);
        }
        warn!(logi_conn_id, %error, "Failed to start P2P client upgrade worker; falling back to WLAN");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    /// 将测试用地址文本解析为 `SocketAddr`；非法字面量会使测试失败。
    fn addr(value: &str) -> SocketAddr {
        value.parse().expect("socket address")
    }

    /// 同一时刻只允许一个 P2P 会话；释放令牌后下一次获取应成功。
    #[test]
    fn p2p_session_token_is_exclusive_and_released() {
        let token = P2pSessionToken::acquire().expect("first P2P session");
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }

    /// 确认私网地址被视为局域网地址，而 P2P、外网、链路本地与 IPv6 地址不计入。
    #[test]
    fn lan_addresses_are_recognised() {
        assert!(addr_is_lan(addr("192.168.2.131:44523")));
        assert!(addr_is_lan(addr("10.1.2.3:1234")));
        assert!(!addr_is_lan(addr("192.168.49.1:44523")));
        assert!(!addr_is_lan(addr("8.8.8.8:53")));
        assert!(!addr_is_lan(addr("169.254.10.1:1234")));
        assert!(!addr_is_lan(addr("[fe80::1]:1234")));
    }

    /// 确认缺少可用 P2P 后端时不会声明或允许 Wi-Fi Direct 升级。
    #[test]
    fn platforms_without_p2p_never_offer_upgrade() {
        if p2p_supported() {
            return;
        }
        // 连着 Wi-Fi 时不声明 medium 32（没连 Wi-Fi 的机器会声明，见函数文档）。
        if lan_wifi_connected() {
            assert!(!p2p_advertise_medium());
        }
        assert!(!p2p_upgrade_allowed(true));
        assert!(!p2p_upgrade_allowed(false));
        // 不能入组时连“拒绝”都不回：手机把任何 upgrade 帧都当成正在接入。
        assert!(p2p_query_response(true, None, "", true).is_none());
        // 能力位里也不能出现 Wi-Fi Direct 标志，否则手机会先问升级。
        assert_eq!(
            wifi_capabilities(None) & crate::continuity::wire::netbus_frame::WIFI_CAPABILITIES_P2P_BITS,
            0
        );
    }

    /// 通用业务（如剪贴板）在同网时保持 WLAN，而互传（`pcmanager:miLyraShareTransfer`）
    /// 因手机端 `J1/q.java` 无 WLAN 回退分支，在平台支持 P2P 时必须允许升级且设备信息持续声明 P2P。
    #[test]
    fn auto_keeps_wlan_for_clipboard_but_allows_mishare_p2p_on_lan() {
        if !p2p_supported() {
            return;
        }
        // 通用业务对端在同一局域网：不升级，避免剪贴板同步切网。
        assert!(!p2p_upgrade_allowed(true));
        assert!(p2p_upgrade_allowed(false));
        // 互传服务（is_mishare = true）：即使同处局域网也允许响应 P2P 升级，避免手机报 36018 / PC正忙。
        assert!(p2p_upgrade_allowed_for_service(true, true));
        assert!(p2p_upgrade_allowed_for_service(true, false));

        note_lan_peer_visible();
        assert!(lan_peer_visible());
        assert!(p2p_advertise_medium());
        assert_eq!(wifi_capabilities(Some(true)), 0x0078_BCEF);
    }
}

#[cfg(test)]
mod native_config_tests {
    use super::p2p_client_upgrade_reply;
    use crate::continuity::wire::netbus_frame::{
        ConnectMediumClientConfig, LogiConnQueryP2pRolePairFrame, LogiConnServerQueryFrame,
    };
    use prost::Message;

    fn phone_query() -> LogiConnServerQueryFrame {
        // 以原生解码结构构造 gc:go 查询：优先级 5、双方允许，网卡 0、链路模式 1。
        let roles = hex::decode("082010201a0c080110051801200130014001").unwrap();
        LogiConnServerQueryFrame {
            client_config: Some(ConnectMediumClientConfig {
                medium_type: 32,
                frequency: 5805,
                ..Default::default()
            }),
            can_be_client: true,
            can_be_server: Some(true),
            role_select_type: 1,
            p2p_role_pair: Some(LogiConnQueryP2pRolePairFrame::decode(&roles[..]).unwrap()),
        }
    }

    #[test]
    fn p2p_reply_uses_native_card_and_transport_fields() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()), "192.0.2.10", "02:00:00:00:00:01", 2437,
        );
        let query = reply.server_query.unwrap();
        assert_eq!(reply.frame_type, 2);
        assert!(query.can_be_client);
        assert_eq!(query.can_be_server, Some(false));
        assert_eq!(query.role_select_type, 1);
        assert_eq!(query.client_config.unwrap().frequency, 5805);
        // 网卡字段 5/7 保持 0，链路模式字段 6/8 为 1，不得混入评分或频率。
        assert_eq!(
            hex::encode(query.p2p_role_pair.unwrap().encode_to_vec()),
            "082010201a0a08011005180130014001",
        );
    }

    #[test]
    fn p2p_reply_omits_unavailable_native_wlan_info() {
        let reply = p2p_client_upgrade_reply(
            Some(&phone_query()), "192.0.2.10", "02:00:00:00:00:01", 2437,
        );
        let config = reply.server_query.unwrap().client_config.unwrap();
        assert_eq!(config.mac_addr, "02:00:00:00:00:01");
        assert!(config.wlan_info.is_empty());
        let wire = config.encode_to_vec();
        assert!(!wire.windows(b"192.0.2.10".len()).any(|part| part == b"192.0.2.10"));
    }

    #[test]
    fn p2p_reply_preserves_legacy_role_selection_without_inventing_pairs() {
        let query = LogiConnServerQueryFrame {
            can_be_client: true,
            can_be_server: Some(true),
            ..Default::default()
        };
        for peer in [None, Some(&query)] {
            let reply = p2p_client_upgrade_reply(peer, "192.0.2.10", "", 2437);
            let query = reply.server_query.unwrap();
            assert_eq!(query.role_select_type, 0);
            assert!(query.p2p_role_pair.is_none());
        }
    }

    #[test]
    fn p2p_reply_does_not_offer_unsupported_roles_or_a_go_peer_cannot_host() {
        let mut query = phone_query();
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 2;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437);
        assert!(reply.server_query.unwrap().p2p_role_pair.unwrap().role_pairs.is_empty());
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].role_pair_type = 1;
        query.p2p_role_pair.as_mut().unwrap().role_pairs[0].can_be_server = false;
        let reply = p2p_client_upgrade_reply(Some(&query), "192.0.2.10", "", 2437);
        assert!(reply.server_query.unwrap().p2p_role_pair.unwrap().role_pairs.is_empty());
    }
}
