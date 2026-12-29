//! 基于零位置权限 `wlanapi.dll` 接口的 WLAN 频率读取、状态查询与 ACM 连接事件监视。
//!
//! 频率读取优先使用 Windows 11 24H2 引入的 `WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY`
//! （原生返回含 6 GHz 与 MLO 多链路的真实中心频率），在旧版 Windows 上降级到
//! `wlan_intf_opcode_channel_number`，并对 6 GHz 与 2.4/5 GHz 重叠信道号做防歧义过滤。
//! 关联等待通过 `WlanRegisterNotification(WLAN_NOTIFICATION_SOURCE_ACM)` 事件驱动，
//! 配合 `WlanEnumInterfaces` 与 WinRT `NetworkInformation` 兜底确认，全程不调用任何位置门控 API。

use anyhow::bail;
use interconnect_core::driver_api::wifi_p2p::WifiBand;
use std::ffi::c_void;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::{BOOL, GUID};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_channel_number,
    wlan_notification_acm_connection_attempt_fail, wlan_notification_acm_connection_complete,
    wlan_notification_acm_connection_start, WlanEnumInterfaces, WlanFreeMemory, WlanGetProfileList,
    WlanQueryInterface, WlanRegisterNotification, DOT11_PHY_TYPE, DOT11_SSID, L2_NOTIFICATION_DATA,
    WLAN_CONNECTION_NOTIFICATION_DATA, WLAN_INTERFACE_INFO_LIST, WLAN_INTERFACE_STATE,
    WLAN_INTF_OPCODE, WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_NONE,
    WLAN_PROFILE_INFO_LIST, WLAN_RATE_SET, WLAN_REASON_CODE_ADHOC_SECURITY_FAILURE,
    WLAN_REASON_CODE_ASSOCIATION_FAILURE, WLAN_REASON_CODE_ASSOCIATION_TIMEOUT,
    WLAN_REASON_CODE_CONFLICT_SECURITY, WLAN_REASON_CODE_DISCONNECT_TIMEOUT,
    WLAN_REASON_CODE_DRIVER_DISCONNECTED, WLAN_REASON_CODE_KEY_MISMATCH,
    WLAN_REASON_CODE_MSMSEC_BASE, WLAN_REASON_CODE_MSMSEC_CANCELLED,
    WLAN_REASON_CODE_MSMSEC_END, WLAN_REASON_CODE_NETWORK_NOT_AVAILABLE,
    WLAN_REASON_CODE_NETWORK_NOT_COMPATIBLE, WLAN_REASON_CODE_PRE_SECURITY_FAILURE,
    WLAN_REASON_CODE_PROFILE_NOT_COMPATIBLE, WLAN_REASON_CODE_ROAMING_FAILURE,
    WLAN_REASON_CODE_ROAMING_SECURITY_FAILURE, WLAN_REASON_CODE_SECURITY_FAILURE,
    WLAN_REASON_CODE_SECURITY_MISSING, WLAN_REASON_CODE_SECURITY_TIMEOUT,
    WLAN_REASON_CODE_START_SECURITY_FAILURE, WLAN_REASON_CODE_SUCCESS,
    WLAN_REASON_CODE_TOO_MANY_SECURITY_ATTEMPTS, WLAN_REASON_CODE_UI_REQUEST_TIMEOUT,
    WLAN_REASON_CODE_UNSUPPORTED_SECURITY_SET, WLAN_REASON_CODE_UNSUPPORTED_SECURITY_SET_BY_OS,
    WLAN_REASON_CODE_USER_CANCELLED,
};

/// Windows 11 24H2 新增的实时连接质量操作码（`wlanapi.h` 中 `wlan_intf_opcode_realtime_connection_quality = 19`）。
const WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY: WLAN_INTF_OPCODE = WLAN_INTF_OPCODE(19);
/// 兜底轮询系统连接状态的最小间隔，避免每 50 ms 取消切片都枚举 COM/WinRT。
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(300);
/// `ScanMiss` 后重发 `WlanConnect` 前的退避等待时长。
pub(crate) const SCAN_MISS_RETRY_DELAY: Duration = Duration::from_millis(450);

/// 与 Windows SDK `wlanapi.h` 中 `WLAN_REALTIME_CONNECTION_QUALITY_LINK_INFO` 严格对齐的 ABI 布局。
#[repr(C)]
struct WlanRealtimeConnectionQualityLinkInfo {
    uc_link_id: u8,
    ul_channel_center_frequency_mhz: u32,
    ul_bandwidth: u32,
    l_rssi: i32,
    wlan_rate_set: WLAN_RATE_SET,
}

/// 与 Windows SDK `wlanapi.h` 中 `WLAN_REALTIME_CONNECTION_QUALITY` 严格对齐的 ABI 布局。
#[repr(C)]
struct WlanRealtimeConnectionQuality {
    dot11_phy_type: DOT11_PHY_TYPE,
    ul_link_quality: u32,
    ul_rx_rate: u32,
    ul_tx_rate: u32,
    b_is_mlo_connection: BOOL,
    ul_num_links: u32,
    links_info: [WlanRealtimeConnectionQualityLinkInfo; 1],
}

/// 查询指定 WLAN 接口的当前中心频率（MHz）。
///
/// 优先通过 `WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY` 直接读取真实频率（支持 6 GHz 与 MLO），
/// 若旧版系统不支持或无有效链路，再回退到 `wlan_intf_opcode_channel_number` 并按 `supports_6ghz` 去歧义。
pub(crate) fn query_interface_frequency_mhz(
    handle: HANDLE,
    guid: &GUID,
    supports_6ghz: bool,
) -> Option<u32> {
    query_realtime_connection_quality_frequency_mhz(handle, guid)
        .or_else(|| query_channel_number_frequency_mhz(handle, guid, supports_6ghz))
}

/// 通过 `WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY` 读取多链路中最高有效中心频率（MHz）。
fn query_realtime_connection_quality_frequency_mhz(handle: HANDLE, guid: &GUID) -> Option<u32> {
    let mut size = 0u32;
    let mut data: *mut c_void = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在同步调用期间有效，`&mut size` 与 `&mut data` 为有效栈变量输出指针；非空 `data` 必然在下方由 `WlanFreeMemory` 释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY,
            None,
            &mut size,
            &mut data,
            None,
        )
    };
    if code != ERROR_SUCCESS.0 || data.is_null() {
        if !data.is_null() {
            // SAFETY: `data` 由本次 `WlanQueryInterface` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(data) };
        }
        return None;
    }

    let header = std::mem::offset_of!(WlanRealtimeConnectionQuality, links_info);
    let link_size = std::mem::size_of::<WlanRealtimeConnectionQualityLinkInfo>();
    let mut best_frequency = None;
    if (size as usize) >= header {
        let raw = data as *const WlanRealtimeConnectionQuality;
        // SAFETY: 已确认返回 `ERROR_SUCCESS`、`data` 非空对齐且 `size >= offset_of!(WlanRealtimeConnectionQuality, links_info)`，读取 `ul_num_links` 位于有效缓冲区内。
        let num_links = unsafe { std::ptr::addr_of!((*raw).ul_num_links).read() } as usize;
        let max_links = (size as usize - header) / link_size;
        let count = num_links.min(max_links);
        // SAFETY: `links_info` 偏移量为 `header`，`count <= (size - header) / link_size`，按 `count` 步进访问均在缓冲区边界内。
        let links_base = unsafe {
            std::ptr::addr_of!((*raw).links_info).cast::<WlanRealtimeConnectionQualityLinkInfo>()
        };
        best_frequency = (0..count)
            .filter_map(|index| {
                // SAFETY: `index < count`，`links_base.add(index)` 指向缓冲区内有效对齐的 `WlanRealtimeConnectionQualityLinkInfo`。
                let link = unsafe { &*links_base.add(index) };
                normalize_realtime_frequency_mhz(link.ul_channel_center_frequency_mhz)
            })
            .max();
    }

    // SAFETY: `data` 由本次 `WlanQueryInterface` 分配，此前所有读取与借用均已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(data) };
    best_frequency
}

/// 归一化实时连接质量链路频率：同时兼容 kHz（`>= 1_000_000`）与 MHz（`2400..=7125`），
/// 并以 `WifiBand::from_frequency_mhz` 校验合法性。
pub(crate) fn normalize_realtime_frequency_mhz(raw: u32) -> Option<u32> {
    let mhz = if raw >= 1_000_000 {
        raw / 1000
    } else if (2400..=7125).contains(&raw) {
        raw
    } else {
        return None;
    };
    WifiBand::from_frequency_mhz(mhz).map(|_| mhz)
}

/// 通过 `wlan_intf_opcode_channel_number` 读取当前信道号并转换为中心频率（MHz）。
fn query_channel_number_frequency_mhz(
    handle: HANDLE,
    guid: &GUID,
    supports_6ghz: bool,
) -> Option<u32> {
    let mut size = 0u32;
    let mut data: *mut c_void = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在同步调用期间有效，`&mut size` 与 `&mut data` 为有效输出指针；非空 `data` 在下方释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            wlan_intf_opcode_channel_number,
            None,
            &mut size,
            &mut data,
            None,
        )
    };
    if code != ERROR_SUCCESS.0 || data.is_null() || size < 4 {
        if !data.is_null() {
            // SAFETY: `data` 由本次 `WlanQueryInterface` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(data) };
        }
        return None;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS`、`data` 非空且 `size >= 4`，该操作码返回 32 位信道号。
    let channel = unsafe { *(data as *const u32) };
    // SAFETY: `data` 由本次 `WlanQueryInterface` 分配，读取完成后仅释放一次。
    unsafe { WlanFreeMemory(data) };
    channel_number_to_frequency_mhz(channel, supports_6ghz)
}

/// 将 802.11 信道号换算为中心频率（MHz）。
///
/// 对 6 GHz 与 2.4 GHz（1/2/5/9/13）或 5 GHz（149..=177 且 `ch % 4 == 1`）重叠的信道号，
/// 若网卡支持 6 GHz（`supports_6ghz == true`）则返回 `None` 以避免误报频段。
pub(crate) fn channel_number_to_frequency_mhz(channel: u32, supports_6ghz: bool) -> Option<u32> {
    match channel {
        ch if ((17..=145).contains(&ch) || (181..=233).contains(&ch)) && ch % 4 == 1 => {
            Some(5950 + ch * 5)
        }
        ch if (36..=144).contains(&ch) && ch % 4 == 0 => Some(5000 + ch * 5),
        ch if matches!(ch, 3 | 4 | 6..=8 | 10..=12) => Some(2407 + ch * 5),
        14 => Some(2484),
        ch if matches!(ch, 1 | 2 | 5 | 9 | 13) => {
            if supports_6ghz {
                None
            } else {
                Some(2407 + ch * 5)
            }
        }
        ch if (149..=177).contains(&ch) && ch % 4 == 1 => {
            if supports_6ghz {
                None
            } else {
                Some(5000 + ch * 5)
            }
        }
        _ => None,
    }
}

/// 通过 `WlanEnumInterfaces` 查询指定接口当前的 `WLAN_INTERFACE_STATE`；未找到或失败时返回 `None`。
pub(crate) fn query_interface_state(handle: HANDLE, guid: &GUID) -> Option<WLAN_INTERFACE_STATE> {
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    // SAFETY: `handle` 由调用方保证有效，`&mut list` 为有效输出指针；非空列表在下方由 `WlanFreeMemory` 释放。
    let code = unsafe { WlanEnumInterfaces(handle, None, &mut list) };
    if code != ERROR_SUCCESS.0 || list.is_null() {
        if !list.is_null() {
            // SAFETY: `list` 由本次 `WlanEnumInterfaces` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(list as *const c_void) };
        }
        return None;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `list` 非空，指向有效对齐的 `WLAN_INTERFACE_INFO_LIST`。
    let count = unsafe { (*list).dwNumberOfItems } as usize;
    // SAFETY: `list` 有效且非空，获取变长数组 `InterfaceInfo` 的首元素指针用于按 `count` 遍历。
    let base = unsafe { (*list).InterfaceInfo.as_ptr() };
    let mut state = None;
    for index in 0..count {
        // SAFETY: `index < dwNumberOfItems`，`base.add(index)` 位于 `WlanEnumInterfaces` 分配的合法范围内。
        let info = unsafe { &*base.add(index) };
        if info.InterfaceGuid == *guid {
            state = Some(info.isState);
            break;
        }
    }
    // SAFETY: `list` 由本次 `WlanEnumInterfaces` 分配，此前所有借用均已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(list as *const c_void) };
    state
}

/// 通过免位置权限的 `WlanGetProfileList` 枚举指定无线网卡上已保存的 WLAN profile 名称列表。
pub(crate) fn list_wlan_profiles(handle: HANDLE, guid: &GUID) -> Vec<String> {
    let mut list: *mut WLAN_PROFILE_INFO_LIST = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在同步调用期间有效，`&mut list` 为有效输出指针；非空列表在下方由 `WlanFreeMemory` 释放。
    let code = unsafe { WlanGetProfileList(handle, guid, None, &mut list) };
    if code != ERROR_SUCCESS.0 || list.is_null() {
        if !list.is_null() {
            // SAFETY: `list` 由本次 `WlanGetProfileList` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(list as *const c_void) };
        }
        return Vec::new();
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `list` 非空，指向有效对齐的 `WLAN_PROFILE_INFO_LIST`。
    let count = unsafe { (*list).dwNumberOfItems } as usize;
    // SAFETY: `list` 有效且非空，获取变长数组 `ProfileInfo` 首元素指针用于按 `count` 遍历。
    let base = unsafe { (*list).ProfileInfo.as_ptr() };
    let mut profiles = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: `index < dwNumberOfItems`，`base.add(index)` 位于 `WlanGetProfileList` 分配的合法范围内。
        let info = unsafe { &*base.add(index) };
        let name = utf16_nul_to_string(&info.strProfileName);
        if !name.is_empty() {
            profiles.push(name);
        }
    }
    // SAFETY: `list` 由本次 `WlanGetProfileList` 分配，此前所有借用均已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(list as *const c_void) };
    profiles
}

/// 从已保存的 WLAN profile 列表中解析真实 `wlanapi` profile 名称。
///
/// 排除 `excluded_profile` 后优先精确匹配 `nla_profile`，若因 NLA 自动附加 `" 2"` 等后缀而未命中，
/// 再按 `ssid` 精确匹配；仍未找到时返回 `None`。
pub(crate) fn resolve_wlan_profile_name(
    profiles: &[String],
    ssid: &str,
    nla_profile: &str,
    excluded_profile: &str,
) -> Option<String> {
    let is_excluded = |name: &str| !excluded_profile.is_empty() && name == excluded_profile;
    if !nla_profile.is_empty() && !is_excluded(nla_profile) {
        if let Some(found) = profiles.iter().find(|profile| profile.as_str() == nla_profile) {
            return Some(found.clone());
        }
    }
    if !ssid.is_empty() && !is_excluded(ssid) {
        if let Some(found) = profiles.iter().find(|profile| profile.as_str() == ssid) {
            return Some(found.clone());
        }
    }
    None
}

/// 判断 `ScanMiss` 后剩余时间是否足够退避重发一次 `WlanConnect`。
pub(crate) fn should_retry_scan_miss(
    kind: AcmFailureKind,
    remaining: Duration,
    retry_delay: Duration,
) -> bool {
    kind == AcmFailureKind::ScanMiss && remaining > retry_delay + Duration::from_millis(300)
}

/// 按 50 ms 切片执行可取消等待；完整等待结束返回 `true`，中途被停止返回 `false`。
pub(crate) fn wait_cancellable(duration: Duration, check_stop: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    while !check_stop() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
    false
}

/// ACM 回调向等待线程传递的连接生命周期事件。
#[derive(Debug, Clone, PartialEq, Eq)]
enum AcmEvent {
    Start {
        ssid: String,
        profile: String,
    },
    Complete {
        ssid: String,
        profile: String,
        reason_code: u32,
    },
    AttemptFail {
        ssid: String,
        profile: String,
        reason_code: u32,
    },
}

/// ACM 连接失败的归一化分类，供热点连接与 P2P 入组统一映射错误语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcmFailureKind {
    /// 目标网络不可见或扫描未命中。
    ScanMiss,
    /// 安全认证、密钥或配置不兼容失败。
    AuthFailed,
    /// 已进入关联流程但在预算内超时或中途断开。
    ConnectTimeout,
    /// 连接请求未产生有效进度即结束。
    Ignored,
}

/// `AcmWatcher::wait_for_target` 的等待结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AcmWaitOutcome {
    /// 目标 SSID 或 profile 已成功连接。
    Connected,
    /// 连接失败或超时。
    Failed {
        kind: AcmFailureKind,
        reason_code: Option<u32>,
    },
    /// 调用方主动取消或停止等待。
    Stopped,
}

/// 传给 `WlanRegisterNotification` 回调的堆分配上下文。
struct AcmContext {
    guid: GUID,
    tx: mpsc::Sender<AcmEvent>,
}

/// 基于 `WLAN_NOTIFICATION_SOURCE_ACM` 的事件监视器。
///
/// 析构顺序约束：调用方必须保证 `AcmWatcher` 在 `WlanCloseHandle(handle, ...)` 之前释放。
/// `Drop` 会先调用 `WlanRegisterNotification(..., WLAN_NOTIFICATION_SOURCE_NONE, ...)` 同步等待
/// 正在执行的系统回调返回，随后再回收堆上下文指针。
pub(crate) struct AcmWatcher {
    handle: HANDLE,
    guid: GUID,
    rx: mpsc::Receiver<AcmEvent>,
    ctx_ptr: *mut AcmContext,
}

impl AcmWatcher {
    /// 在指定 `wlanapi` 句柄上注册 ACM 通知监视器；调用方需在 `WlanConnect` 之前调用。
    pub(crate) fn register(handle: HANDLE, guid: GUID) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let ctx_ptr = Box::into_raw(Box::new(AcmContext { guid, tx }));
        // SAFETY: `handle` 由调用方保证在 `AcmWatcher` 存活期内有效；`ctx_ptr` 指向堆上有效 `AcmContext`，
        // 若注册失败会立即在下方回收，若注册成功则在 `Drop` 先注销通知后再回收。
        let code = unsafe {
            WlanRegisterNotification(
                handle,
                WLAN_NOTIFICATION_SOURCE_ACM,
                false,
                Some(acm_callback),
                Some(ctx_ptr as *const c_void),
                None,
                None,
            )
        };
        if code != ERROR_SUCCESS.0 {
            // SAFETY: 注册失败后系统不会持有或调用 `ctx_ptr`，此处独占回收一次防内存泄漏。
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            bail!("注册 Windows WLAN ACM 通知失败（code={code}）");
        }
        Ok(Self {
            handle,
            guid,
            rx,
            ctx_ptr,
        })
    }

    /// 清空通道内尚未消费的旧 ACM 事件，避免重试 `WlanConnect` 时读到上一轮残留事件。
    pub(crate) fn drain_pending(&self) {
        while self.rx.try_recv().is_ok() {}
    }

    /// 在给定预算内等待目标 SSID 或 profile 完成连接。
    ///
    /// 每 50 ms 响应一次取消标记，并在通道超时时按 `FALLBACK_POLL_INTERVAL` 节流调用
    /// `query_interface_state` 与 `connected_profile_for_adapter` 做兜底确认，防止偶发漏事件。
    pub(crate) fn wait_for_target(
        &self,
        target_ssid: &str,
        target_profile: &str,
        budget: Duration,
        check_stop: &dyn Fn() -> bool,
    ) -> AcmWaitOutcome {
        let deadline = Instant::now() + budget;
        let mut last_fallback_poll = Instant::now();
        let mut saw_progress = false;
        let mut last_fail_reason: Option<u32> = None;

        while !check_stop() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = remaining.min(Duration::from_millis(50));
            match self.rx.recv_timeout(slice) {
                Ok(AcmEvent::Start { ssid, profile }) => {
                    if matches_target(&ssid, &profile, target_ssid, target_profile) {
                        saw_progress = true;
                    }
                }
                Ok(AcmEvent::Complete {
                    ssid,
                    profile,
                    reason_code,
                }) => {
                    if matches_target(&ssid, &profile, target_ssid, target_profile) {
                        if reason_code == WLAN_REASON_CODE_SUCCESS {
                            return AcmWaitOutcome::Connected;
                        }
                        return AcmWaitOutcome::Failed {
                            kind: classify_acm_failure(reason_code, saw_progress),
                            reason_code: Some(reason_code),
                        };
                    }
                }
                Ok(AcmEvent::AttemptFail {
                    ssid,
                    profile,
                    reason_code,
                }) => {
                    if matches_target(&ssid, &profile, target_ssid, target_profile) {
                        saw_progress = true;
                        last_fail_reason = Some(reason_code);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if last_fallback_poll.elapsed() >= FALLBACK_POLL_INTERVAL {
                        last_fallback_poll = Instant::now();
                        if self.is_connected_to_target(target_ssid, target_profile) {
                            return AcmWaitOutcome::Connected;
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        if check_stop() {
            return AcmWaitOutcome::Stopped;
        }
        if self.is_connected_to_target(target_ssid, target_profile) {
            return AcmWaitOutcome::Connected;
        }
        if let Some(reason_code) = last_fail_reason {
            AcmWaitOutcome::Failed {
                kind: classify_acm_failure(reason_code, saw_progress),
                reason_code: Some(reason_code),
            }
        } else {
            AcmWaitOutcome::Failed {
                kind: if saw_progress {
                    AcmFailureKind::ConnectTimeout
                } else {
                    AcmFailureKind::Ignored
                },
                reason_code: None,
            }
        }
    }

    /// 通过 `WlanEnumInterfaces` + WinRT `NetworkInformation` 检查当前接口是否已连上目标网络。
    fn is_connected_to_target(&self, target_ssid: &str, target_profile: &str) -> bool {
        if query_interface_state(self.handle, &self.guid) != Some(wlan_interface_state_connected) {
            return false;
        }
        crate::network::connected_profile_for_adapter(&self.guid).is_some_and(|profile| {
            matches_target(&profile.ssid, &profile.profile_name, target_ssid, target_profile)
        })
    }
}

impl Drop for AcmWatcher {
    fn drop(&mut self) {
        // SAFETY: 必须先注销 WLAN 通知（Windows 会同步等待所有在途回调退出），
        // 再回收 `self.ctx_ptr`；调用方保证 `AcmWatcher` 在 `WlanCloseHandle` 之前析构。
        unsafe {
            let _ = WlanRegisterNotification(
                self.handle,
                WLAN_NOTIFICATION_SOURCE_NONE,
                false,
                None,
                None,
                None,
                None,
            );
            drop(Box::from_raw(self.ctx_ptr));
        }
    }
}

/// 判断 ACM 通知码是否携带 `WLAN_CONNECTION_NOTIFICATION_DATA` 连接载荷。
fn is_connection_acm_notification(code: i32) -> bool {
    code == wlan_notification_acm_connection_start.0
        || code == wlan_notification_acm_connection_complete.0
        || code == wlan_notification_acm_connection_attempt_fail.0
}

/// WLAN ACM 系统回调：严禁在回调内调用任何 `wlanapi` 函数，仅解析通知载荷并发送到通道。
unsafe extern "system" fn acm_callback(data: *mut L2_NOTIFICATION_DATA, context: *mut c_void) {
    if data.is_null() || context.is_null() {
        return;
    }
    // SAFETY: Windows 回调保证 `data` 在本次调用期间有效对齐，`context` 为 `AcmWatcher::register` 传入的堆指针且在注销前保持存活。
    let notif = unsafe { &*data };
    // SAFETY: `context` 指向由 `AcmWatcher` 持有的有效 `AcmContext`，在 `Drop` 完成注销前不会被释放。
    let ctx = unsafe { &*(context as *const AcmContext) };

    if notif.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM || notif.InterfaceGuid != ctx.guid {
        return;
    }
    // 必须先按 `NotificationCode` 过滤出连接类通知，再按 `WLAN_CONNECTION_NOTIFICATION_DATA` 校验长度并解引用。
    let code = notif.NotificationCode as i32;
    if !is_connection_acm_notification(code) {
        return;
    }
    let min_size = std::mem::offset_of!(WLAN_CONNECTION_NOTIFICATION_DATA, strProfileXml);
    if notif.pData.is_null() || (notif.dwDataSize as usize) < min_size {
        return;
    }

    let raw = notif.pData as *const WLAN_CONNECTION_NOTIFICATION_DATA;
    // SAFETY: 已先验证 `NotificationCode` 属于连接开始/完成/尝试失败三类通知（其 `pData` ABI 类型均为
    // `WLAN_CONNECTION_NOTIFICATION_DATA`），且 `notif.pData` 非空、`dwDataSize >= offset_of!(..., strProfileXml)`，
    // 因此读取以下三个头部字段严格位于系统缓冲区合法范围内。
    let (profile, ssid, reason_code) = unsafe {
        let profile_buf = std::ptr::addr_of!((*raw).strProfileName).read();
        let dot11_ssid = std::ptr::addr_of!((*raw).dot11Ssid).read();
        let reason = std::ptr::addr_of!((*raw).wlanReasonCode).read();
        (
            utf16_nul_to_string(&profile_buf),
            dot11_ssid_to_string(&dot11_ssid),
            reason,
        )
    };

    let event = if code == wlan_notification_acm_connection_start.0 {
        AcmEvent::Start { ssid, profile }
    } else if code == wlan_notification_acm_connection_complete.0 {
        AcmEvent::Complete {
            ssid,
            profile,
            reason_code,
        }
    } else {
        AcmEvent::AttemptFail {
            ssid,
            profile,
            reason_code,
        }
    };
    let _ = ctx.tx.send(event);
}

/// 将 `WLAN_REASON_CODE_*` 映射为统一的连接失败分类。
pub(crate) fn classify_acm_failure(reason_code: u32, saw_progress: bool) -> AcmFailureKind {
    match reason_code {
        WLAN_REASON_CODE_NETWORK_NOT_AVAILABLE => AcmFailureKind::ScanMiss,
        WLAN_REASON_CODE_KEY_MISMATCH
        | WLAN_REASON_CODE_SECURITY_FAILURE
        | WLAN_REASON_CODE_PRE_SECURITY_FAILURE
        | WLAN_REASON_CODE_START_SECURITY_FAILURE
        | WLAN_REASON_CODE_ADHOC_SECURITY_FAILURE
        | WLAN_REASON_CODE_ROAMING_SECURITY_FAILURE
        | WLAN_REASON_CODE_TOO_MANY_SECURITY_ATTEMPTS
        | WLAN_REASON_CODE_UNSUPPORTED_SECURITY_SET
        | WLAN_REASON_CODE_UNSUPPORTED_SECURITY_SET_BY_OS
        | WLAN_REASON_CODE_SECURITY_MISSING
        | WLAN_REASON_CODE_CONFLICT_SECURITY
        | WLAN_REASON_CODE_NETWORK_NOT_COMPATIBLE
        | WLAN_REASON_CODE_PROFILE_NOT_COMPATIBLE => AcmFailureKind::AuthFailed,
        WLAN_REASON_CODE_MSMSEC_CANCELLED | WLAN_REASON_CODE_USER_CANCELLED => {
            if saw_progress {
                AcmFailureKind::ConnectTimeout
            } else {
                AcmFailureKind::Ignored
            }
        }
        code if (WLAN_REASON_CODE_MSMSEC_BASE..=WLAN_REASON_CODE_MSMSEC_END).contains(&code) => {
            AcmFailureKind::AuthFailed
        }
        WLAN_REASON_CODE_ASSOCIATION_TIMEOUT
        | WLAN_REASON_CODE_SECURITY_TIMEOUT
        | WLAN_REASON_CODE_DISCONNECT_TIMEOUT
        | WLAN_REASON_CODE_UI_REQUEST_TIMEOUT => AcmFailureKind::ConnectTimeout,
        WLAN_REASON_CODE_ASSOCIATION_FAILURE
        | WLAN_REASON_CODE_ROAMING_FAILURE
        | WLAN_REASON_CODE_DRIVER_DISCONNECTED => {
            if saw_progress {
                AcmFailureKind::ConnectTimeout
            } else {
                AcmFailureKind::Ignored
            }
        }
        _ => {
            if saw_progress {
                AcmFailureKind::ConnectTimeout
            } else {
                AcmFailureKind::Ignored
            }
        }
    }
}

fn matches_target(ssid: &str, profile: &str, target_ssid: &str, target_profile: &str) -> bool {
    (!target_ssid.is_empty() && ssid == target_ssid)
        || (!target_profile.is_empty() && profile == target_profile)
}

fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn dot11_ssid_to_string(ssid: &DOT11_SSID) -> String {
    let len = usize::try_from(ssid.uSSIDLength)
        .unwrap_or(0)
        .min(ssid.ucSSID.len());
    String::from_utf8_lossy(&ssid.ucSSID[..len]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::WiFi::WLAN_REASON_CODE_MSMSEC_PSK_MISMATCH_SUSPECTED;

    #[test]
    fn normalize_realtime_frequency_handles_mhz_khz_and_invalid_values() {
        assert_eq!(normalize_realtime_frequency_mhz(2412), Some(2412));
        assert_eq!(normalize_realtime_frequency_mhz(5180), Some(5180));
        assert_eq!(normalize_realtime_frequency_mhz(5955), Some(5955));
        assert_eq!(normalize_realtime_frequency_mhz(2_412_000), Some(2412));
        assert_eq!(normalize_realtime_frequency_mhz(5_745_000), Some(5745));
        assert_eq!(normalize_realtime_frequency_mhz(6_115_000), Some(6115));
        assert_eq!(normalize_realtime_frequency_mhz(0), None);
        assert_eq!(normalize_realtime_frequency_mhz(3000), None);
        assert_eq!(normalize_realtime_frequency_mhz(9_000_000), None);
    }

    #[test]
    fn channel_number_conversion_disambiguates_6ghz_overlap() {
        // 无歧义 6 GHz 信道（17..=145 及 181..=233 且 ch % 4 == 1）
        assert_eq!(channel_number_to_frequency_mhz(37, true), Some(6135));
        assert_eq!(channel_number_to_frequency_mhz(37, false), Some(6135));
        assert_eq!(channel_number_to_frequency_mhz(181, true), Some(6855));
        assert_eq!(channel_number_to_frequency_mhz(233, false), Some(7115));

        // 无歧义 5 GHz 信道（36..=144 且 ch % 4 == 0，含 DFS）
        assert_eq!(channel_number_to_frequency_mhz(36, true), Some(5180));
        assert_eq!(channel_number_to_frequency_mhz(52, true), Some(5260));
        assert_eq!(channel_number_to_frequency_mhz(100, false), Some(5500));
        assert_eq!(channel_number_to_frequency_mhz(144, true), Some(5720));

        // 无歧义 2.4 GHz 信道
        assert_eq!(channel_number_to_frequency_mhz(6, true), Some(2437));
        assert_eq!(channel_number_to_frequency_mhz(11, true), Some(2462));
        assert_eq!(channel_number_to_frequency_mhz(14, true), Some(2484));

        // 2.4 GHz 与 6 GHz 重叠信道（1, 2, 5, 9, 13）
        for ch in [1, 2, 5, 9, 13] {
            assert_eq!(channel_number_to_frequency_mhz(ch, true), None);
            assert_eq!(channel_number_to_frequency_mhz(ch, false), Some(2407 + ch * 5));
        }

        // 5 GHz 与 6 GHz 重叠信道（149..=177 且 ch % 4 == 1）
        for ch in [149, 153, 157, 161, 165, 177] {
            assert_eq!(channel_number_to_frequency_mhz(ch, true), None);
            assert_eq!(channel_number_to_frequency_mhz(ch, false), Some(5000 + ch * 5));
        }

        assert_eq!(channel_number_to_frequency_mhz(0, false), None);
        assert_eq!(channel_number_to_frequency_mhz(15, false), None);
    }

    #[test]
    fn classify_acm_failure_maps_reason_codes() {
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_NETWORK_NOT_AVAILABLE, false),
            AcmFailureKind::ScanMiss
        );
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_KEY_MISMATCH, true),
            AcmFailureKind::AuthFailed
        );
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_MSMSEC_PSK_MISMATCH_SUSPECTED, true),
            AcmFailureKind::AuthFailed
        );
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_ASSOCIATION_TIMEOUT, false),
            AcmFailureKind::ConnectTimeout
        );
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_ASSOCIATION_FAILURE, true),
            AcmFailureKind::ConnectTimeout
        );
        assert_eq!(
            classify_acm_failure(WLAN_REASON_CODE_ASSOCIATION_FAILURE, false),
            AcmFailureKind::Ignored
        );
    }

    #[test]
    fn is_connection_acm_notification_accepts_only_connection_codes() {
        assert!(is_connection_acm_notification(
            wlan_notification_acm_connection_start.0
        ));
        assert!(is_connection_acm_notification(
            wlan_notification_acm_connection_complete.0
        ));
        assert!(is_connection_acm_notification(
            wlan_notification_acm_connection_attempt_fail.0
        ));
        // 其他 ACM 事件（如 scan_complete / disconnected 等）不得进入连接载荷强转。
        assert!(!is_connection_acm_notification(7));
        assert!(!is_connection_acm_notification(21));
    }

    #[test]
    fn resolve_wlan_profile_name_handles_nla_suffix_and_exclusion() {
        let profiles = vec![
            "ExampleHome".to_owned(),
            "ExampleOffice-Profile".to_owned(),
            "xiaomi-p2p-gc-1".to_owned(),
        ];
        // 精确命中 NLA 名称
        assert_eq!(
            resolve_wlan_profile_name(
                &profiles,
                "ExampleOffice",
                "ExampleOffice-Profile",
                "xiaomi-p2p-gc-1",
            )
            .as_deref(),
            Some("ExampleOffice-Profile")
        );
        // NLA 带 " 2" 后缀时回退按 SSID 精确命中真实 profile
        assert_eq!(
            resolve_wlan_profile_name(
                &profiles,
                "ExampleHome",
                "ExampleHome 2",
                "xiaomi-p2p-gc-1",
            )
            .as_deref(),
            Some("ExampleHome")
        );
        // 排除临时 P2P profile
        assert_eq!(
            resolve_wlan_profile_name(
                &profiles,
                "DIRECT-fixture",
                "xiaomi-p2p-gc-1",
                "xiaomi-p2p-gc-1",
            ),
            None
        );
        // 未在 profile 列表中找到时返回 None
        assert_eq!(
            resolve_wlan_profile_name(&profiles, "UnknownSsid", "UnknownSsid 2", ""),
            None
        );
    }

    #[test]
    fn should_retry_scan_miss_respects_failure_kind_and_remaining_budget() {
        let delay = SCAN_MISS_RETRY_DELAY;
        assert!(should_retry_scan_miss(
            AcmFailureKind::ScanMiss,
            delay + Duration::from_millis(301),
            delay
        ));
        assert!(!should_retry_scan_miss(
            AcmFailureKind::ScanMiss,
            delay + Duration::from_millis(300),
            delay
        ));
        assert!(!should_retry_scan_miss(
            AcmFailureKind::AuthFailed,
            Duration::from_secs(5),
            delay
        ));
        assert!(!should_retry_scan_miss(
            AcmFailureKind::ConnectTimeout,
            Duration::from_secs(5),
            delay
        ));
    }
}
