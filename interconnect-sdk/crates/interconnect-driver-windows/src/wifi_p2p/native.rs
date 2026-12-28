//! Windows 的 Wi-Fi Direct（P2P）接入后端。
//!
//! 上层提供 GO 组的 `ssid` / `pwd` —— 这是 Android
//! `WifiP2pGroup.getPassphrase()` 的语义，即**邀请 legacy 客户端按普通 WPA2-PSK
//! AP 关联**。所以这里不碰 WinRT 的 `Windows.Devices.WiFiDirect`（那条路要求
//! `proximity` 包能力，本产物是便携 exe），而是直接用 `wlanapi.dll`：
//!
//! 1. `WlanOpenHandle` + `WlanEnumInterfaces` 选一张无线网卡；
//! 2. `WlanScan` / `WlanGetAvailableNetworkList` 只为诊断留证据；
//! 3. `WlanSetProfile(..., WLAN_PROFILE_USER, ...)` 写临时 profile（免提权）；
//! 4. `WlanConnect` 后轮询 `wlan_intf_opcode_current_connection`；
//! 5. `GetAdaptersAddresses` 等 GO 的 DHCP 分配 `192.168.49.0/24` 地址。
//!
//! 失败按 `P2pJoinResult` 分类写进驱动诊断记录，
//! 供诊断页展示。加入 P2P 会断开当前 WLAN，`P2pWlanGuard` 在 drop 时删 profile
//! 并让 Windows 自动回连原网络。

use interconnect_core::driver_api::wifi_p2p::{P2pJoinGuard, WifiConnectionState};
use interconnect_core::driver_api::StopToken;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use tracing::{debug, info, warn};

use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceGuidToLuid, GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_MULTICAST, GET_ADAPTERS_ADDRESSES_FLAGS, IF_TYPE_IEEE80211,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_LUID_LH};
use windows::Win32::NetworkManagement::WiFi::{
    dot11_BSS_type_infrastructure, wlan_connection_mode_profile, wlan_interface_state_connected,
    wlan_interface_state_not_ready, wlan_intf_opcode_current_connection, WlanCloseHandle,
    WlanConnect, WlanDeleteProfile, WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory,
    WlanGetAvailableNetworkList, WlanGetNetworkBssList, WlanOpenHandle, WlanQueryInterface,
    WlanScan, WlanSetProfile, DOT11_SSID,
    WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES, WLAN_AVAILABLE_NETWORK_LIST,
    WLAN_BSS_LIST, WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS,
    WLAN_INTERFACE_INFO_LIST, WLAN_INTERFACE_STATE, WLAN_PROFILE_USER,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

use super::P2pSessionToken;
use interconnect_core::driver_api::wifi_p2p::{
    P2pBackend, P2pCapabilities, P2pJoinConfig, P2pJoinError, P2pJoinResult, P2pStatus,
};

/// 临时 profile 名称前缀；后缀按进程与会话生成，避免覆盖用户已有的同名 profile。
const PROFILE_NAME: &str = "xiaomi-p2p-gc";
static PROFILE_SERIAL: AtomicU64 = AtomicU64::new(0);
/// 扫描窗口只用于诊断与失败分类，不阻塞后续 profile 关联，因此给两轮即可。
const SURVEY_BUDGET: Duration = Duration::from_secs(2);
const CONNECT_BUDGET: Duration = Duration::from_secs(6);
const DHCP_BUDGET: Duration = Duration::from_secs(6);
/// 从开始到拿到地址的硬上限。手机在 WLAN 上只等约 15 s 就放弃 P2P，
/// 而关联一开始就会把单网卡从原 AP 摘下来，所以必须比 15 s 短。
const JOIN_BUDGET: Duration = Duration::from_secs(12);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// GO 固定网段（`DEFAULT_P2P_CLIENT_IP` 同源）。
const P2P_SUBNET: [u8; 3] = [192, 168, 49];

/// 探测 `wlanapi` 句柄与可用无线接口，并返回 `Ready`、`Unsupported` 或 `Failed`；不验证具体手机 GO 组。
pub fn probe() -> P2pStatus {
    let handle = match open_handle() {
        Ok(handle) => handle,
        Err(err) => {
            return P2pStatus::Failed {
                error: format!("{err:#}"),
            };
        }
    };
    let interfaces = match enumerate_interfaces(handle) {
        Ok(list) => list,
        Err(err) => {
            // SAFETY: `handle` 由上方 `open_handle()` 打开并独占，错误退出前关闭一次。
            unsafe {
                let _ = WlanCloseHandle(handle, None);
            }
            return P2pStatus::Failed {
                error: format!("{err:#}"),
            };
        }
    };
    let usable = interfaces.iter().any(|interface| interface.ready);
    let result = match pick_interface(&interfaces) {
        Some(interface) => P2pStatus::Ready {
            backend: P2pBackend::WlanApi,
            interface: interface.description.clone(),
            interface_guid: guid_to_string(&interface.guid),
            capabilities: P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: super::virtual_go::winrt_advertisement_publisher_available(),
            },
        },
        None => P2pStatus::Unsupported {
            reason: if interfaces.is_empty() {
                "未找到无线网卡（或 WLAN 服务未运行）".to_owned()
            } else if usable {
                "无线网卡驱动报未就绪（可能正在切换网络）".to_owned()
            } else {
                "无线网卡处于未就绪状态（可能被禁用或飞行模式）".to_owned()
            },
        },
    };
    // SAFETY: `handle` 由本函数打开并独占，探测已结束，此处关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    result
}

/// 按平台入组参数加入 GO 组；成功返回本机 P2P IPv4 与清理守卫，失败返回带分类的错误。
///
/// `suppress_background_scan` 为 `true` 时，诊断扫描窗口跳过主动 `WlanScan`（仅读缓存列表），
/// 避免投屏播放期触发单网卡离信道卡顿。
#[allow(dead_code)]
pub fn join(
    cfg: &P2pJoinConfig,
    stop: &StopToken,
    suppress_background_scan: bool,
) -> anyhow::Result<(Ipv4Addr, String, P2pWlanGuard)> {
    join_staged(cfg, stop, suppress_background_scan, None, &|| true, &|| true)
}

/// 分阶段入组：在扫描窗口和即将写 profile / 调用 `WlanConnect` 前实时复核网卡关联状态与许可，
/// 防止扫描期间用户刚连上其他 Wi-Fi 被 5 秒状态缓存掩盖或误切网。
pub fn join_staged(
    cfg: &P2pJoinConfig,
    stop: &StopToken,
    suppress_background_scan: bool,
    wifi_state_cache: Option<&Mutex<Option<(Instant, WifiConnectionState)>>>,
    active: &dyn Fn() -> bool,
    will_associate: &dyn Fn() -> bool,
) -> anyhow::Result<(Ipv4Addr, String, P2pWlanGuard)> {
    stop.check()?;
    if !active() {
        return Err(join_error(
            P2pJoinResult::Aborted,
            "Wi-Fi 入组许可已撤销",
        ));
    }
    let ssid = cfg.ssid.trim().to_owned();
    if ssid.is_empty() {
        return Err(join_error(
            P2pJoinResult::ScanMiss,
            "P2P 入组参数未提供 SSID",
        ));
    }
    let pwd = cfg.pwd.trim().to_owned();
    let deadline = Instant::now() + JOIN_BUDGET;
    info!(
        %ssid,
        channel = cfg.channel,
        band = cfg.band_type,
        auth = cfg.auth_type,
        "Connecting Windows PC to phone's Wi-Fi Direct P2P Group Owner"
    );

    let session = P2pSessionToken::acquire().map_err(|err| {
        anyhow::Error::new(P2pJoinError::new(
            P2pJoinResult::Aborted,
            format!("{err:#}"),
        ))
    })?;
    // 仅驱动自身负责观察 WinRT P2P 诊断；入组失败或取消均在返回时停止 Watch。
    let _watch = P2pDeviceWatch::start("before-legacy-join", JOIN_BUDGET, stop.clone());
    let handle = open_handle().map_err(|err| {
        join_error(
            P2pJoinResult::Aborted,
            format!("WlanOpenHandle failed: {err:#}"),
        )
    })?;
    let profile_name = format!(
        "{PROFILE_NAME}-{}-{}",
        std::process::id(),
        PROFILE_SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    let mut guard = P2pWlanGuard {
        handle,
        guid: GUID::zeroed(),
        profile: HSTRING::from(profile_name.as_str()),
        ssid: ssid.clone(),
        profile_written: false,
        association_attempted: false,
        previous_profile: None,
        _session: session,
    };
    let interfaces = enumerate_interfaces(handle).map_err(|err| {
        join_error(
            P2pJoinResult::Aborted,
            format!("WlanEnumInterfaces failed: {err:#}"),
        )
    })?;
    let interface = pick_interface(&interfaces).ok_or_else(|| {
        join_error(
            P2pJoinResult::Aborted,
            "未找到可用的无线网卡（禁用/飞行模式？）",
        )
    })?;
    guard.guid = interface.guid;
    let initial_connection =
        current_state(handle, &guard.guid).and_then(|(state, current_ssid, _, _, profile)| {
            (state == wlan_interface_state_connected).then_some((current_ssid, profile))
        });
    guard.previous_profile = initial_connection
        .as_ref()
        .and_then(|(_, profile)| (!profile.is_empty()).then(|| profile.clone()));
    debug!(interface = %interface.description, "Selected WLAN interface for P2P join");

    // 1) 扫描窗口：只用于诊断与失败分类，profile 本身可以连隐藏 SSID。
    let saw_ssid = survey_network(
        &guard,
        &ssid,
        remaining(deadline, SURVEY_BUDGET),
        stop,
        suppress_background_scan,
        active,
    );
    stop.check()?;
    if !active() {
        return Err(join_error(
            P2pJoinResult::Aborted,
            "扫描期间检测到直连许可已撤销",
        ));
    }
    debug!(%ssid, saw_ssid, "Wi-Fi Direct SSID survey finished");

    // 2) 写 profile 并关联：先 WPA2PSK/AES，失败再用 WPAPSK/TKIP 试一次。
    let attempts = if pwd.is_empty() {
        vec![Security::Open]
    } else {
        vec![Security::Wpa2PskAes, Security::WpaPskTkip]
    };
    let mut saw_association = false;
    let mut last_error = String::new();
    let mut connected = false;
    for (index, security) in attempts.iter().enumerate() {
        stop.check()?;
        if !active() {
            return Err(join_error(
                P2pJoinResult::Aborted,
                "入组期间直连许可已撤销",
            ));
        }
        let budget = remaining(deadline, CONNECT_BUDGET);
        if budget.is_zero() {
            last_error = format!("join budget {JOIN_BUDGET:?} exhausted before associating");
            break;
        }
        let xml = profile_xml(&profile_name, &ssid, &pwd, *security);
        if let Err(err) = set_profile(&guard, &xml) {
            last_error = format!("WlanSetProfile failed: {err:#}");
            warn!(%ssid, ?security, error = %last_error, "Failed to write P2P profile");
            continue;
        }
        guard.profile_written = true;
        stop.check()?;
        // 真正调用 WlanConnect 切网前清空 5 秒状态缓存并实时重读当前网卡关联状态，
        // 封死扫描与 WlanSetProfile 期间用户刚连上自身 Wi-Fi 的检查空窗。
        if let Some(cache) = wifi_state_cache {
            if let Ok(mut slot) = cache.lock() {
                *slot = None;
            }
        }
        let fresh_connected =
            current_state(handle, &guard.guid).and_then(|(state, current_ssid, _, _, profile)| {
                (state == wlan_interface_state_connected).then_some((current_ssid, profile))
            });
        if should_abort_before_wlan_connect(
            &ssid,
            &profile_name,
            initial_connection
                .as_ref()
                .map(|(s, p)| (s.as_str(), p.as_str())),
            fresh_connected
                .as_ref()
                .map(|(s, p)| (s.as_str(), p.as_str())),
        ) {
            return Err(join_error(
                P2pJoinResult::Aborted,
                "关联前检测到用户已连接新的 Wi-Fi 网络，已中止切网",
            ));
        }
        if !guard.association_attempted {
            if let Some((_, ref fresh_profile)) = fresh_connected {
                if !fresh_profile.is_empty() && fresh_profile != &profile_name {
                    guard.previous_profile = Some(fresh_profile.clone());
                }
            }
        }
        if !will_associate() {
            return Err(join_error(
                P2pJoinResult::Aborted,
                "入组关联前检测到网络状态变更或直连许可已撤销",
            ));
        }
        if let Err(err) = connect_profile(&guard, &guard.profile) {
            last_error = format!("WlanConnect failed: {err:#}");
            warn!(%ssid, ?security, error = %last_error, "WlanConnect rejected the P2P profile");
            continue;
        }
        guard.association_attempted = true;
        match wait_associated(&guard, &ssid, budget, stop) {
            Association::Connected => {
                info!(%ssid, ?security, "Associated with phone's Wi-Fi Direct P2P Group Owner");
                connected = true;
                break;
            }
            Association::Progressing => {
                saw_association = true;
                last_error = "association did not complete before timeout".to_owned();
            }
            Association::Ignored => {
                last_error = "profile never reached the associating state".to_owned();
            }
        }
        stop.check()?;
        if index + 1 < attempts.len() {
            debug!(%ssid, "Retrying P2P association with the legacy WPA/TKIP profile");
        }
    }
    if !connected {
        let result = if saw_association {
            P2pJoinResult::ConnectTimeout
        } else if saw_ssid {
            P2pJoinResult::AuthFailed
        } else {
            P2pJoinResult::ScanMiss
        };
        return Err(join_error(result, last_error));
    }

    // 3) 等 GO 的 DHCP 分配地址。只接受 P2P 网段（默认 192.168.49.0/24，
    //    或手机在 `kcp_server` / `local_ip` 里声明的那个 /24），别把别的网卡地址当成功。
    let expected_subnet = declared_subnet(cfg);
    let dhcp_budget = remaining(deadline, DHCP_BUDGET);
    let local_ip = wait_for_p2p_ipv4(dhcp_budget, &guard.guid, expected_subnet, stop, active);
    stop.check()?;
    if !active() {
        return Err(join_error(
            P2pJoinResult::Aborted,
            "等待 P2P 地址期间直连许可已撤销",
        ));
    }
    let local_ip = local_ip.ok_or_else(|| {
        join_error(
            P2pJoinResult::NoDhcpLease,
            format!(
                "关联成功但 {dhcp_budget:?} 内未获得 P2P 网段地址（期望 {}.{}.{}.* 或手机声明网段；GO 未运行 DHCP？）",
                P2P_SUBNET[0], P2P_SUBNET[1], P2P_SUBNET[2]
            ),
        )
    })?;
    info!(%ssid, %local_ip, "P2P link ready on Windows");
    Ok((local_ip, guid_to_string(&guard.guid), guard))
}

/// 读取对端已声明的 P2P `/24` 网段（对端 IPv4 优先，其次本机关联地址）；缺失或无效时返回 `None`。
fn declared_subnet(cfg: &P2pJoinConfig) -> Option<[u8; 3]> {
    let peer = cfg
        .peer_ipv4
        .or_else(|| cfg.local_ip.trim().parse::<Ipv4Addr>().ok())?;
    let octets = peer.octets();
    Some([octets[0], octets[1], octets[2]])
}

/// 本机是否已关联到 Wi-Fi 热点；查询失败为 Unknown，不能视为已确认断网。
pub fn wlan_connection_state(
    cached: &Mutex<Option<(Instant, WifiConnectionState)>>,
) -> WifiConnectionState {
    const TTL: Duration = Duration::from_secs(5);
    if let Ok(cached) = cached.lock() {
        if let Some((at, connected)) = cached.as_ref() {
            if at.elapsed() < TTL {
                return *connected;
            }
        }
    }
    let connected = (|| -> Option<bool> {
        let handle = open_handle().ok()?;
        let value = enumerate_interfaces(handle)
            .map(|interfaces| {
                interfaces.iter().any(|interface| {
                    interface.ready
                        && interface.connected
                        && !is_virtual_interface(&interface.description)
                })
            })
            .ok();
        // SAFETY: `handle` 由本闭包通过 `open_handle()` 打开并独占，枚举完成后关闭一次。
        unsafe {
            let _ = WlanCloseHandle(handle, None);
        }
        value
    })();
    let connected = match connected {
        Some(true) => WifiConnectionState::Connected,
        Some(false) => WifiConnectionState::Disconnected,
        None => WifiConnectionState::Unknown,
    };
    if let Ok(mut cached) = cached.lock() {
        *cached = Some((Instant::now(), connected));
    }
    connected
}

/// 绕过 5 秒状态缓存实时读取将用于 P2P 入组的物理无线接口连接状态与当前关联 SSID，
/// 并顺带刷新共享缓存，防止后续读端继续看到陈旧状态。
pub fn live_wlan_association(
    cached: &Mutex<Option<(Instant, WifiConnectionState)>>,
) -> (WifiConnectionState, Option<String>, Option<String>) {
    let queried = (|| -> Option<(WifiConnectionState, WifiConnectionState, Option<String>, Option<String>)> {
        let handle = open_handle().ok()?;
        let result = enumerate_interfaces(handle).ok().map(|interfaces| {
            let any_connected = interfaces.iter().any(|interface| {
                interface.ready
                    && interface.connected
                    && !is_virtual_interface(&interface.description)
            });
            let overall = if any_connected {
                WifiConnectionState::Connected
            } else {
                WifiConnectionState::Disconnected
            };
            match pick_interface(&interfaces) {
                None => (overall, overall, None, None),
                Some(picked) => {
                    let guid_str = guid_to_string(&picked.guid);
                    if !picked.connected {
                        (
                            overall,
                            WifiConnectionState::Disconnected,
                            None,
                            Some(guid_str),
                        )
                    } else {
                        let ssid = current_state(handle, &picked.guid).and_then(
                            |(state, current_ssid, _, _, profile)| {
                                if state != wlan_interface_state_connected {
                                    return None;
                                }
                                let token = if !current_ssid.trim().is_empty() {
                                    current_ssid.trim().to_owned()
                                } else {
                                    profile.trim().to_owned()
                                };
                                (!token.is_empty()).then_some(token)
                            },
                        );
                        (
                            overall,
                            WifiConnectionState::Connected,
                            ssid,
                            Some(guid_str),
                        )
                    }
                }
            }
        });
        // SAFETY: `handle` 由本闭包通过 `open_handle()` 打开并独占，查询完成后关闭一次。
        unsafe {
            let _ = WlanCloseHandle(handle, None);
        }
        result
    })();

    match queried {
        Some((overall, picked_state, ssid, guid)) => {
            if let Ok(mut slot) = cached.lock() {
                *slot = Some((Instant::now(), overall));
            }
            (picked_state, ssid, guid)
        }
        None => {
            if let Ok(mut slot) = cached.lock() {
                *slot = Some((Instant::now(), WifiConnectionState::Unknown));
            }
            (WifiConnectionState::Unknown, None, None)
        }
    }
}

/// 返回本机无线网卡 MAC（大写冒号分隔）与当前工作频率（MHz）；读取失败回退为空串与 0。
///
/// 结果缓存 30 秒：快照每秒刷新一次，没必要每次都开 WLAN 句柄。
pub fn wifi_mac_and_freq(cached: &Mutex<Option<(Instant, String, u32)>>) -> (String, u32) {
    const TTL: Duration = Duration::from_secs(30);
    if let Ok(cached) = cached.lock() {
        if let Some((at, mac, frequency)) = cached.as_ref() {
            if at.elapsed() < TTL {
                return (mac.clone(), *frequency);
            }
        }
    }
    let value = compute_wifi_mac_and_freq();
    if let Ok(mut cached) = cached.lock() {
        *cached = Some((Instant::now(), value.0.clone(), value.1));
    }
    value
}

/// 计算无线网卡 MAC 与当前连接频率；无法通过 BSS 表确认频率时用 `0` 表示未知。
fn compute_wifi_mac_and_freq() -> (String, u32) {
    let handle = match open_handle() {
        Ok(handle) => handle,
        Err(_) => return (wifi_mac_for(None), 0),
    };
    let interfaces = enumerate_interfaces(handle).unwrap_or_default();
    let join = pick_interface(&interfaces);
    let cochannel = interfaces
        .iter()
        .find(|interface| interface.ready && interface.connected)
        .or(join.as_ref());
    let mac = wifi_mac_for(
        join.as_ref()
            .map(|interface| interface.description.as_str()),
    );
    let frequency = cochannel
        .and_then(|interface| bss_frequency_mhz(handle, &interface.guid))
        .unwrap_or(0);
    // SAFETY: `handle` 由本函数通过 `open_handle()` 打开并独占，所有查询已结束，此处关闭一次。
    unsafe {
        let _ = WlanCloseHandle(handle, None);
    }
    (mac, frequency)
}

/// 按当前连接的 BSSID 从 WLAN BSS 列表读取中心频率；接口未连接或 API 无匹配时返回 `None`。
pub(super) fn bss_frequency_mhz(handle: HANDLE, guid: &GUID) -> Option<u32> {
    let (state, _, bssid, security_enabled, _) = current_state(handle, guid)?;
    if state != wlan_interface_state_connected || bssid == [0; 6] {
        return None;
    }
    let mut list: *mut WLAN_BSS_LIST = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在调用期间有效，`&mut list` 为有效输出指针；非空列表由下方 `WlanFreeMemory` 释放。
    let code = unsafe {
        WlanGetNetworkBssList(
            handle,
            guid,
            None,
            dot11_BSS_type_infrastructure,
            security_enabled,
            None,
            &mut list,
        )
    };
    if code != ERROR_SUCCESS.0 || list.is_null() {
        if !list.is_null() {
            // SAFETY: `list` 由 `WlanGetNetworkBssList` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(list as *const core::ffi::c_void) };
        }
        return None;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `list` 非空，指向有效对齐的 `WLAN_BSS_LIST`。
    let count = unsafe { (*list).dwNumberOfItems } as usize;
    // SAFETY: `list` 有效且非空，获取变长数组首元素指针用于按 `dwNumberOfItems` 边界遍历。
    let entries = unsafe { (*list).wlanBssEntries.as_ptr() };
    let frequency = (0..count)
        .find_map(|index| {
            // SAFETY: `index < dwNumberOfItems`，`entries.add(index)` 位于 `wlanapi` 分配的 `WLAN_BSS_LIST` 有效范围内。
            let entry = unsafe { &*entries.add(index) };
            (entry.dot11Bssid == bssid).then_some(entry.ulChCenterFrequency)
        })
        .and_then(frequency_mhz_from_khz);
    // SAFETY: `list` 由本次 `WlanGetNetworkBssList` 分配，此前所有借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(list as *const core::ffi::c_void) };
    frequency
}

/// 将 WLAN BSS 中心频率从 kHz 转为 MHz；零值或非 Wi-Fi 频段值返回 `None`。
fn frequency_mhz_from_khz(frequency_khz: u32) -> Option<u32> {
    let frequency_mhz = frequency_khz / 1000;
    (frequency_mhz >= 2400).then_some(frequency_mhz)
}

// ---------------------------------------------------------------------------
// wlanapi 薄封装
// ---------------------------------------------------------------------------

/// 打开 WLAN API 客户端句柄；系统 WLAN 服务不可用时返回错误。
pub(super) fn open_handle() -> anyhow::Result<HANDLE> {
    let mut negotiated = 0u32;
    let mut handle = HANDLE::default();
    // 2 = 客户端支持的最高版本（Windows Vista+）。
    // SAFETY: `&mut negotiated` 与 `&mut handle` 为有效栈变量输出指针；调用方负责最终调用 `WlanCloseHandle` 关闭返回的句柄。
    let code = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
    if code != ERROR_SUCCESS.0 {
        bail!("WLAN API 不可用（WlanOpenHandle code {code}）");
    }
    Ok(handle)
}

#[derive(Debug, Clone)]
/// WLAN API 枚举到的接口及其当前连接状态。
pub(super) struct WlanInterface {
    /// 标识此 WLAN 接口的 Windows GUID。
    pub(super) guid: GUID,
    /// 系统报告的网卡描述。
    pub(super) description: String,
    /// 接口当前是否已连接网络。
    pub(super) connected: bool,
    /// 接口是否就绪；`false` 表示驱动未就绪或接口被禁用。
    pub(super) ready: bool,
}

/// 枚举 WLAN 接口；API 调用失败时返回错误，空指针列表表示没有接口。
pub(super) fn enumerate_interfaces(handle: HANDLE) -> anyhow::Result<Vec<WlanInterface>> {
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    // SAFETY: `handle` 由调用方保证有效，`&mut list` 为有效输出指针；成功分配的列表在函数末尾释放。
    let code = unsafe { WlanEnumInterfaces(handle, None, &mut list) };
    if code != ERROR_SUCCESS.0 {
        bail!("WlanEnumInterfaces code {code}");
    }
    if list.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `list` 非空，指向有效对齐的 `WLAN_INTERFACE_INFO_LIST`。
    let count = unsafe { (*list).dwNumberOfItems } as usize;
    // SAFETY: `list` 有效且非空，获取变长数组 `InterfaceInfo` 的首元素指针用于按 `count` 遍历。
    let base = unsafe { (*list).InterfaceInfo.as_ptr() };
    let mut interfaces = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: `index < dwNumberOfItems`，`base.add(index)` 位于 `WlanEnumInterfaces` 分配的合法范围内。
        let info = unsafe { &*base.add(index) };
        interfaces.push(WlanInterface {
            guid: info.InterfaceGuid,
            description: wide_to_string(&info.strInterfaceDescription),
            connected: info.isState == wlan_interface_state_connected,
            ready: info.isState != wlan_interface_state_not_ready,
        });
    }
    // SAFETY: `list` 由本次 `WlanEnumInterfaces` 分配，所有借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(list as *const core::ffi::c_void) };
    Ok(interfaces)
}

/// 选一张真实无线网卡：排除虚拟适配器与未就绪网卡，优先空闲接口；无候选时返回 `None`。
/// 空闲接口可避免把原 AP 的主网卡摘下。
pub(super) fn pick_interface(interfaces: &[WlanInterface]) -> Option<WlanInterface> {
    let usable: Vec<&WlanInterface> = interfaces
        .iter()
        .filter(|interface| interface.ready && !is_virtual_interface(&interface.description))
        .collect();
    // 优先用“空闲”的那张网卡：加入 P2P 组会把该网卡从原 AP 上摘下来，
    // 双网卡机器（例如板载 + USB Wi-Fi）因此可以保持主网卡不断网。
    usable
        .iter()
        .find(|interface| !interface.connected)
        .or_else(|| usable.iter().find(|interface| interface.connected))
        .map(|interface| (*interface).clone())
}

/// 根据网卡描述判断它是否为虚拟或 Wi-Fi Direct 虚拟接口。
pub(super) fn is_virtual_interface(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    lower.contains("wi-fi direct")
        || lower.contains("virtual")
        || lower.contains("hyper-v")
        || lower.contains("tap-")
}

/// 扫描窗口：轮询 `WlanScan` + 可用网络列表，返回是否见过目标 SSID。
///
/// 当 `suppress_background_scan` 为 `true` 时，跳过主动 `WlanScan`，仅读取系统缓存的可用网络列表。
fn survey_network(
    guard: &P2pWlanGuard,
    ssid: &str,
    budget: Duration,
    stop: &StopToken,
    suppress_background_scan: bool,
    active: &dyn Fn() -> bool,
) -> bool {
    if !active() {
        return false;
    }
    if suppress_background_scan {
        debug!(ssid, "Background Wi-Fi scan suppressed; checking cached network list only");
        return available_networks(guard)
            .ok()
            .is_some_and(|networks| networks.iter().any(|network| network.0 == ssid));
    }
    let deadline = Instant::now() + budget;
    let mut saw = false;
    while Instant::now() < deadline && !stop.is_stopped() && active() {
        // SAFETY: `guard.handle` 与 `&guard.guid` 在守卫借用期内有效，`WlanScan` 为异步触发调用不持有指针借用。
        unsafe {
            let _ = WlanScan(guard.handle, &guard.guid, None, None, None);
        }
        if !wait_or_stop(stop, remaining(deadline, Duration::from_millis(700))) || !active() {
            break;
        }
        if let Ok(networks) = available_networks(guard) {
            if let Some(network) = networks.iter().find(|network| network.0 == ssid) {
                saw = true;
                debug!(
                    ssid,
                    connectable = network.1,
                    reason = network.2,
                    "Phone P2P SSID is visible"
                );
                break;
            }
        }
    }
    saw
}

/// 查询指定接口可见的网络，返回 `(SSID, 是否可连接, 不可连接原因)`；API 失败时返回错误。
fn available_networks(guard: &P2pWlanGuard) -> anyhow::Result<Vec<(String, bool, u32)>> {
    let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
    // SAFETY: `guard.handle` 与 `&guard.guid` 在守卫借用期内有效，`&mut list` 为有效输出指针；非空列表在下方释放。
    let code = unsafe {
        WlanGetAvailableNetworkList(
            guard.handle,
            &guard.guid,
            WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES,
            None,
            &mut list,
        )
    };
    if code != ERROR_SUCCESS.0 || list.is_null() {
        bail!("WlanGetAvailableNetworkList code {code}");
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS` 且 `list` 非空，指向有效对齐的 `WLAN_AVAILABLE_NETWORK_LIST`。
    let count = unsafe { (*list).dwNumberOfItems } as usize;
    // `Network` 是长度为 1 的定长数组，按指针步进读取第 N 项。
    // SAFETY: `list` 有效且非空，获取变长数组 `Network` 首元素指针用于按 `count` 遍历。
    let base = unsafe { (*list).Network.as_ptr() };
    let mut networks = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: `index < dwNumberOfItems`，`base.add(index)` 位于 `WlanGetAvailableNetworkList` 分配的合法范围内。
        let network = unsafe { &*base.add(index) };
        networks.push((
            ssid_to_string(&network.dot11Ssid),
            network.bNetworkConnectable.as_bool(),
            network.wlanNotConnectableReason,
        ));
    }
    // SAFETY: `list` 由本次 `WlanGetAvailableNetworkList` 分配，所有借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(list as *const core::ffi::c_void) };
    Ok(networks)
}

/// 入组参数 `auth_type` 对应的 WLAN profile 认证与加密组合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Security {
    /// 无认证的开放网络。
    Open,
    /// WPA2-PSK 与 AES 加密。
    Wpa2PskAes,
    /// WPA-PSK 与 TKIP 加密。
    WpaPskTkip,
}

/// 生成 WLAN XML profile；非 ASCII SSID 编码为十六进制，凭据按 XML 转义。
fn profile_xml(profile_name: &str, ssid: &str, pwd: &str, security: Security) -> String {
    let ssid_block = if ssid.is_ascii() {
        format!("<name>{}</name>", xml_escape(ssid))
    } else {
        let hex: String = ssid.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        format!("<hex>{hex}</hex>")
    };
    let (auth, cipher, key_block) = match security {
        Security::Open => ("open", "none", String::new()),
        Security::Wpa2PskAes => (
            "WPA2PSK",
            "AES",
            format!(
                "<sharedKey><keyType>passPhrase</keyType><protected>false</protected>\
                 <keyMaterial>{}</keyMaterial></sharedKey>",
                xml_escape(pwd)
            ),
        ),
        Security::WpaPskTkip => (
            "WPAPSK",
            "TKIP",
            format!(
                "<sharedKey><keyType>passPhrase</keyType><protected>false</protected>\
                 <keyMaterial>{}</keyMaterial></sharedKey>",
                xml_escape(pwd)
            ),
        ),
    };
    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>{profile_name}</name>
  <SSIDConfig><SSID>{ssid_block}</SSID><nonBroadcast>true</nonBroadcast></SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>auto</connectionMode>
  <MSM><security>
    <authEncryption><authentication>{auth}</authentication><encryption>{cipher}</encryption><useOneX>false</useOneX></authEncryption>
    {key_block}
  </security></MSM>
</WLANProfile>"#
    )
}

/// 将 XML profile 写入当前用户的 WLAN 配置；Windows 返回错误码或原因码时失败。
fn set_profile(guard: &P2pWlanGuard, xml: &str) -> anyhow::Result<()> {
    let xml = HSTRING::from(xml);
    let mut reason = 0u32;
    // SAFETY: `guard.handle`、`&guard.guid`、`&xml` 与 `&mut reason` 在同步调用期间均有效。
    let code = unsafe {
        WlanSetProfile(
            guard.handle,
            &guard.guid,
            WLAN_PROFILE_USER,
            &xml,
            PCWSTR::null(),
            true,
            None,
            &mut reason,
        )
    };
    if code != ERROR_SUCCESS.0 {
        bail!("WlanSetProfile code {code}, reason {reason}");
    }
    Ok(())
}

/// 请求 WLAN API 连接守卫持有的 profile；连接请求未能提交时返回错误。
fn connect_profile(guard: &P2pWlanGuard, profile: &HSTRING) -> anyhow::Result<()> {
    let parameters = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: wlan_connection_mode_profile,
        strProfile: PCWSTR(profile.as_ptr()),
        pDot11Ssid: std::ptr::null_mut(),
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: dot11_BSS_type_infrastructure,
        dwFlags: 0,
    };
    // SAFETY: `guard.handle`、`&guard.guid` 与 `parameters`（引用当前存活的 `profile`）在 `WlanConnect` 同步返回前均有效。
    let code = unsafe { WlanConnect(guard.handle, &guard.guid, &parameters, None) };
    if code != ERROR_SUCCESS.0 {
        bail!("WlanConnect code {code}");
    }
    Ok(())
}

/// 关联轮询结束时观测到的连接进度。
enum Association {
    /// 已关联到目标 SSID。
    Connected,
    /// 观测到 associating/authenticating 状态，但没在预算内完成。
    Progressing,
    /// 连接请求被忽略，连 associating 都没到。
    Ignored,
}

/// 在给定预算内等待目标 SSID 关联，返回已连接、仍在进行或未开始的状态。
fn wait_associated(
    guard: &P2pWlanGuard,
    ssid: &str,
    budget: Duration,
    stop: &StopToken,
) -> Association {
    let deadline = Instant::now() + budget;
    let mut progressed = false;
    while Instant::now() < deadline && !stop.is_stopped() {
        match current_state(guard.handle, &guard.guid) {
            Some((state, current_ssid, _, _, _)) => {
                if state == wlan_interface_state_connected && current_ssid == ssid {
                    return Association::Connected;
                }
                if state != wlan_interface_state_not_ready {
                    progressed = true;
                }
            }
            None => {}
        }
        if !wait_or_stop(stop, remaining(deadline, POLL_INTERVAL)) {
            break;
        }
    }
    if progressed {
        Association::Progressing
    } else {
        Association::Ignored
    }
}

/// 查询当前 WLAN 接口状态、SSID、BSSID、安全标记与 profile 名；API 查询失败时返回 `None`。
pub(super) fn current_state(
    handle: HANDLE,
    guid: &GUID,
) -> Option<(WLAN_INTERFACE_STATE, String, [u8; 6], bool, String)> {
    let mut size = 0u32;
    let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `handle` 与 `guid` 在调用期间有效，`size` 与 `data` 为有效输出指针；非空结果在下方释放。
    let code = unsafe {
        WlanQueryInterface(
            handle,
            guid,
            wlan_intf_opcode_current_connection,
            None,
            &mut size,
            &mut data,
            None,
        )
    };
    let expected =
        u32::try_from(std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>()).unwrap_or(u32::MAX);
    if code != ERROR_SUCCESS.0 || data.is_null() || size < expected {
        if !data.is_null() {
            // SAFETY: `data` 由 `WlanQueryInterface` 分配且非空，异常路径释放一次防泄漏。
            unsafe { WlanFreeMemory(data) };
        }
        return None;
    }
    // SAFETY: 已确认返回 `ERROR_SUCCESS`、`data` 非空且 `size >= size_of::<WLAN_CONNECTION_ATTRIBUTES>()`，按结构体只读解引用合法。
    let attributes = unsafe { &*(data as *const WLAN_CONNECTION_ATTRIBUTES) };
    let result = (
        attributes.isState,
        ssid_to_string(&attributes.wlanAssociationAttributes.dot11Ssid),
        attributes.wlanAssociationAttributes.dot11Bssid,
        attributes.wlanSecurityAttributes.bSecurityEnabled.as_bool(),
        wide_to_string(&attributes.strProfileName),
    );
    // SAFETY: `data` 由本次 `WlanQueryInterface` 分配，此前对 `attributes` 的借用已结束，此处仅释放一次。
    unsafe { WlanFreeMemory(data) };
    Some(result)
}

/// 将 WLAN 接口 GUID 转换为 IP Helper 使用的接口 LUID；Windows 转换失败时返回 `None`。
pub(super) fn interface_luid_value(guid: &GUID) -> Option<u64> {
    let mut luid = NET_LUID_LH::default();
    // SAFETY: `guid` 与 `&mut luid` 均为有效已初始化指针。
    let code = unsafe { ConvertInterfaceGuidToLuid(guid, &mut luid) };
    if code != ERROR_SUCCESS {
        return None;
    }
    // SAFETY: `ConvertInterfaceGuidToLuid` 已成功写入 `luid`，按 64 位整数视图读取 `Value` 合法。
    Some(unsafe { luid.Value })
}

/// 在目标 WLAN 接口上轮询 P2P IPv4；匹配到地址时返回，超时、预算为零或 LUID 转换失败时返回 `None`。
fn wait_for_p2p_ipv4(
    budget: Duration,
    interface_guid: &GUID,
    expected_subnet: Option<[u8; 3]>,
    stop: &StopToken,
    active: &dyn Fn() -> bool,
) -> Option<Ipv4Addr> {
    if budget.is_zero() || !active() {
        return None;
    }
    let interface_luid = interface_luid_value(interface_guid)?;
    let deadline = Instant::now() + budget;
    loop {
        if stop.is_stopped() || !active() {
            return None;
        }
        if let Some(address) = find_p2p_ipv4(interface_luid, expected_subnet) {
            return Some(address);
        }
        if Instant::now() >= deadline {
            return None;
        }
        if !wait_or_stop(stop, remaining(deadline, POLL_INTERVAL)) {
            return None;
        }
    }
}

/// 将长时间扫描和关联等待切成短轮询，取消不必等完整平台预算耗尽。
fn wait_or_stop(stop: &StopToken, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !stop.is_stopped() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(20)));
    }
    false
}

/// 在已关联的接口上找 P2P IPv4：优先手机声明的 `/24` 网段，再回退默认网段；无匹配地址时返回 `None`。
fn find_p2p_ipv4(interface_luid: u64, expected_subnet: Option<[u8; 3]>) -> Option<Ipv4Addr> {
    let adapters = adapter_addresses().ok()?;
    select_p2p_ipv4(&adapters, interface_luid, expected_subnet)
}

/// 只从已关联接口的无线地址中选 IP，避免同网段的其它无线网卡或有线网卡抢先匹配。
fn select_p2p_ipv4(
    adapters: &[AdapterAddress],
    interface_luid: u64,
    expected_subnet: Option<[u8; 3]>,
) -> Option<Ipv4Addr> {
    let addresses = || {
        adapters
            .iter()
            .filter(|adapter| adapter.is_wireless && adapter.interface_luid == interface_luid)
            .flat_map(|adapter| adapter.ipv4.iter().copied())
    };
    if let Some(subnet) = expected_subnet {
        if let Some(address) = addresses().find(|ip| ip.octets()[..3] == subnet) {
            return Some(address);
        }
    }
    addresses().find(|ip| ip.octets()[..3] == P2P_SUBNET)
}

/// `GetAdaptersAddresses` 返回的网卡标识、运行状态、无线标记、名称/描述、MAC 和 IPv4 地址。
pub(super) struct AdapterAddress {
    /// 网卡是否为 IEEE 802.11 无线接口。
    pub(super) is_wireless: bool,
    /// 接口是否处于运行状态（`IfOperStatusUp`）。
    pub(super) is_up: bool,
    /// IP Helper 报告的接口类型码（如 `IF_TYPE_IEEE80211`）。
    pub(super) if_type: u32,
    /// IP Helper 的接口 LUID，用于匹配 `WLAN_INTERFACE_INFO.InterfaceGuid`。
    pub(super) interface_luid: u64,
    /// IP Helper 报告的网卡友好名。
    pub(super) friendly_name: String,
    /// IP Helper 报告的网卡描述。
    pub(super) description: String,
    /// 物理 MAC（大写冒号分隔）；无法读取时为空串。
    pub(super) mac: String,
    /// 已枚举到的非 loopback IPv4 地址。
    pub(super) ipv4: Vec<Ipv4Addr>,
}

/// 枚举本机网卡及 IPv4 地址；IP Helper 调用失败时返回错误。
pub(super) fn adapter_addresses() -> anyhow::Result<Vec<AdapterAddress>> {
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GET_ADAPTERS_ADDRESSES_FLAGS(GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0);
    let mut size = 0u32;
    // SAFETY: 首段探测传入 `None` 缓冲区仅获取所需字节数，`&mut size` 为有效栈变量输出指针。
    let first = unsafe { GetAdaptersAddresses(AF_UNSPEC, flags, None, None, &mut size) };
    // 111 = ERROR_BUFFER_OVERFLOW（第一次探测尺寸的正常返回）。
    if first != ERROR_BUFFER_OVERFLOW && first != ERROR_SUCCESS.0 {
        bail!("GetAdaptersAddresses code {first}");
    }
    if size == 0 {
        return Ok(Vec::new());
    }

    // `IP_ADAPTER_ADDRESSES_LH` 要求指针对齐，`Vec<u8>` 只保证 1 字节；
    // 用 `Vec<u64>` 做底层分配再把长度换算回字节。
    let mut words = vec![0u64; (size as usize).div_ceil(8)];
    for attempt in 0..2 {
        size = u32::try_from(words.len() * 8).unwrap_or(u32::MAX);
        // SAFETY: `words` 满足 8 字节对齐（满足 `IP_ADAPTER_ADDRESSES_LH` 对齐要求）且独占可写，字节容量与 `size` 一致。
        let code = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                flags,
                None,
                Some(words.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            )
        };
        if code == ERROR_SUCCESS.0 {
            break;
        }
        if code == ERROR_BUFFER_OVERFLOW && attempt == 0 {
            // 适配器集合在两次调用之间变化过：按新尺寸重来一次。
            words = vec![0u64; (size as usize).div_ceil(8)];
            continue;
        }
        bail!("GetAdaptersAddresses code {code}");
    }

    let mut adapters = Vec::new();
    let mut current = words.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !current.is_null() {
        // SAFETY: `current` 非空且指向 `GetAdaptersAddresses` 写入到 `words` 缓冲区内的有效链表节点，在 `words` 存活期只读有效。
        let adapter = unsafe { &*current };
        let mut ipv4 = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        while !unicast.is_null() {
            // SAFETY: `unicast` 非空且指向 `words` 缓冲区内的有效单播地址链表节点。
            let entry = unsafe { &*unicast };
            let sockaddr = entry.Address.lpSockaddr;
            if !sockaddr.is_null() {
                // SAFETY: 已确认 `sockaddr` 非空且位于 `words` 缓冲区内，读取 `SOCKADDR` 首字段 `sa_family` 合法。
                let family = unsafe { (*sockaddr).sa_family };
                if family == AF_INET {
                    // SAFETY: 已验证地址族为 `AF_INET`，按 `SOCKADDR_IN` 只读解引用合法。
                    let sin = unsafe { &*(sockaddr as *const SOCKADDR_IN) };
                    // SAFETY: `IN_ADDR_0` 联合体按 32 位 `S_addr` 视图读取 IPv4 地址合法。
                    let bytes = unsafe { sin.sin_addr.S_un.S_addr }.to_ne_bytes();
                    let ip = Ipv4Addr::from(bytes);
                    if !ip.is_loopback() {
                        ipv4.push(ip);
                    }
                }
            }
            unicast = entry.Next;
        }
        // SAFETY: `NET_LUID_LH` 联合体中 `Value` 为 64 位整数视图，`adapter` 已由 `GetAdaptersAddresses` 初始化。
        let interface_luid = unsafe { adapter.Luid.Value };
        // SAFETY: `adapter.FriendlyName` 为 `GetAdaptersAddresses` 写入到 `words` 缓冲区内的以 NUL 结尾的 UTF-16 字符串指针。
        let friendly_name = unsafe { adapter.FriendlyName.to_string() }.unwrap_or_default();
        // SAFETY: `adapter.Description` 为 `GetAdaptersAddresses` 写入到 `words` 缓冲区内的以 NUL 结尾的 UTF-16 字符串指针。
        let description = unsafe { adapter.Description.to_string() }.unwrap_or_default();
        adapters.push(AdapterAddress {
            interface_luid,
            is_wireless: adapter.IfType == IF_TYPE_IEEE80211,
            is_up: adapter.OperStatus == IfOperStatusUp,
            if_type: adapter.IfType,
            friendly_name,
            description,
            mac: format_mac(&adapter.PhysicalAddress, adapter.PhysicalAddressLength),
            ipv4,
        });
        current = adapter.Next;
    }
    Ok(adapters)
}

const AF_UNSPEC: u32 = 0;

/// 按描述取指定网卡 MAC；`None` 或未匹配时回退到首张真实无线网卡，取不到时返回空串。
fn wifi_mac_for(description: Option<&str>) -> String {
    let adapters = adapter_addresses().unwrap_or_default();
    let matched = description.and_then(|description| {
        adapters.iter().find(|adapter| {
            adapter.is_wireless && adapter.description.eq_ignore_ascii_case(description)
        })
    });
    matched
        .or_else(|| {
            adapters.iter().find(|adapter| {
                adapter.is_wireless
                    && !adapter.mac.is_empty()
                    && !is_virtual_interface(&adapter.description)
            })
        })
        .map(|adapter| adapter.mac.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 清理守卫
// ---------------------------------------------------------------------------

/// 加入 P2P 组后负责恢复网络状态并释放 WLAN API 资源的守卫。
///
/// 写过临时 profile 后一定删除；只有确认网卡仍连着本次目标 SSID 才主动断开，
/// 避免 Drop 时切断用户已经切换到的其它网络。profile 使用唯一名称，不覆盖用户配置。
pub struct P2pWlanGuard {
    /// 本次连接的目标 SSID，用于确认 Drop 时是否可以安全断开。
    ssid: String,
    /// 本次连接使用的 WLAN API 客户端句柄。
    handle: HANDLE,
    /// 本次连接使用的 WLAN 接口 GUID。
    guid: GUID,
    /// 本次连接写入的临时 profile 名称。
    profile: HSTRING,
    /// 是否已经写过临时 profile。
    profile_written: bool,
    /// 已向 WLAN 服务提交临时关联；取消时即使尚未连接，也要撤销请求。
    association_attempted: bool,
    /// 切换前选中接口上的原连接；用户已经连到别的网络时不得覆盖。
    previous_profile: Option<String>,
    /// 同一时刻只允许一个 P2P 会话，避免同一无线网卡并发切换。
    _session: P2pSessionToken,
}

impl P2pJoinGuard for P2pWlanGuard {}

/// 判断在调用 `WlanConnect` 前是否观测到网卡刚连上了非目标的新用户 Wi-Fi：
/// - 入组开始时网卡空闲（`initial == None`），关联前已变为连接其他网络；
/// - 入组开始时连在旧网络 A，扫描或写 profile 期间用户切换到了另一网络 B（`!= target_ssid` 且 `!= owned_profile`）。
fn should_abort_before_wlan_connect(
    target_ssid: &str,
    owned_profile: &str,
    initial: Option<(&str, &str)>,
    current: Option<(&str, &str)>,
) -> bool {
    let Some((cur_ssid, cur_profile)) = current else {
        return false;
    };
    if (!target_ssid.is_empty() && cur_ssid == target_ssid)
        || (!owned_profile.is_empty() && cur_profile == owned_profile)
    {
        return false;
    }
    match initial {
        None => true,
        Some((init_ssid, init_profile)) => cur_ssid != init_ssid && cur_profile != init_profile,
    }
}

/// 只有仍在本次临时关联或尚无已连接 profile 时清理关联并恢复原网络。
fn should_cancel_association(
    attempted: bool,
    current_profile: Option<&str>,
    owned_profile: &str,
) -> bool {
    attempted && current_profile.is_none_or(|profile| profile == owned_profile)
}

impl Drop for P2pWlanGuard {
    /// 断开仍连接到目标组的接口、删除临时 profile 并关闭 WLAN 句柄。
    fn drop(&mut self) {
        if self.profile_written {
            let current_profile =
                current_state(self.handle, &self.guid).and_then(|(state, _, _, _, profile)| {
                    (state == wlan_interface_state_connected).then_some(profile)
                });
            let owned_profile = self.profile.to_string_lossy();
            let cancel = should_cancel_association(
                self.association_attempted,
                current_profile.as_deref(),
                &owned_profile,
            );
            // SAFETY: `self.handle`、`&self.guid` 与 `&self.profile` 在 `Drop` 期间有效，且句柄尚未关闭。
            unsafe {
                if cancel {
                    let _ = WlanDisconnect(self.handle, &self.guid, None);
                }
                let _ = WlanDeleteProfile(self.handle, &self.guid, &self.profile, None);
            }
            if cancel {
                if let Some(previous) = self.previous_profile.as_deref() {
                    // WlanConnect 为异步关联请求；失败时系统仍可以自动恢复原网络。
                    if let Err(err) = connect_profile(self, &HSTRING::from(previous)) {
                        warn!(error = %err, "Previous Wi-Fi restoration request failed");
                    }
                }
            }
            info!(ssid = %self.ssid, "Left the phone's Wi-Fi Direct group and removed the temporary profile");
        }
        // SAFETY: `self.handle` 由 `P2pWlanGuard` 独占所有权且仅在 `Drop` 末尾关闭一次。
        unsafe {
            let _ = WlanCloseHandle(self.handle, None);
        }
    }
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 将平台错误包装为带 P2P 失败分类的错误。
fn join_error(result: P2pJoinResult, message: impl Into<String>) -> anyhow::Error {
    anyhow!(P2pJoinError::new(result, message))
}

/// 返回不超过阶段预算、也不超过整体截止时间的剩余时长；截止后为零。
fn remaining(deadline: Instant, cap: Duration) -> Duration {
    deadline.saturating_duration_since(Instant::now()).min(cap)
}

/// 将以 NUL 结尾的 UTF-16 缓冲区转换为有损 UTF-8 字符串。
fn wide_to_string(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

/// 将 `DOT11_SSID` 的有效字节转换为有损 UTF-8 字符串。
fn ssid_to_string(ssid: &DOT11_SSID) -> String {
    let length = usize::try_from(ssid.uSSIDLength)
        .unwrap_or(0)
        .min(ssid.ucSSID.len());
    String::from_utf8_lossy(&ssid.ucSSID[..length]).to_string()
}

/// 将至少 6 字节的物理地址格式化为大写冒号分隔 MAC；长度不足时返回空串。
fn format_mac(address: &[u8; 8], length: u32) -> String {
    let length = usize::try_from(length).unwrap_or(0).min(address.len());
    if length < 6 {
        return String::new();
    }
    address[..6]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// 转义 XML 文本中的五个预定义实体字符。
fn xml_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Watch 只在本次驱动关联窗口存活，退出时取消并回收观察线程。
struct P2pDeviceWatch {
    stop: StopToken,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl P2pDeviceWatch {
    fn start(tag: &'static str, window: Duration, generation: StopToken) -> Self {
        let stop = StopToken::default();
        let watch_stop = stop.clone();
        let worker = std::thread::Builder::new()
        .name("xiaomi-p2p-watch".to_owned())
        .spawn(move || {
            use windows::Devices::Enumeration::{DeviceInformation, DeviceWatcher};
            use windows::Devices::WiFiDirect::WiFiDirectDevice;
            use windows::Foundation::TypedEventHandler;

            crate::com::ensure_com_initialized();
            let Ok(selector) = WiFiDirectDevice::GetDeviceSelector() else {
                warn!(tag, "Wi-Fi Direct watcher: GetDeviceSelector failed");
                return;
            };
            let Ok(watcher) = DeviceInformation::CreateWatcherAqsFilter(&selector) else {
                warn!(tag, "Wi-Fi Direct watcher creation failed");
                return;
            };
            let handler = TypedEventHandler::<DeviceWatcher, DeviceInformation>::new(
                move |_sender, device| {
                    if let Some(device) = device.as_ref() {
                        let name = device
                            .Name()
                            .map(|name| name.to_string_lossy())
                            .unwrap_or_default();
                        let id = device
                            .Id()
                            .map(|id| id.to_string_lossy())
                            .unwrap_or_default();
                        let paired = device
                            .Pairing()
                            .ok()
                            .and_then(|pairing| pairing.IsPaired().ok())
                            .unwrap_or(false);
                        info!(tag, name = %name, paired, id = %id, "Wi-Fi Direct peer discovered");
                    }
                    Ok(())
                },
            );
            let added = match watcher.Added(&handler) {
                Ok(added) => added,
                Err(err) => {
                    warn!(tag, error = %err, "Wi-Fi Direct watcher: Added handler failed");
                    return;
                }
            };
            if let Err(err) = watcher.Start() {
                warn!(tag, error = %err, "Wi-Fi Direct watcher: start failed");
                let _ = watcher.RemoveAdded(added);
                return;
            }
            info!(
                tag,
                window_ms = window.as_millis() as u64,
                "Wi-Fi Direct discovery started"
            );
            let deadline = Instant::now() + window;
            while !generation.is_stopped() && !watch_stop.is_stopped() && Instant::now() < deadline {
                if !wait_or_stop(&watch_stop, remaining(deadline, Duration::from_millis(20))) {
                    break;
                }
            }
            let _ = watcher.Stop();
            let _ = watcher.RemoveAdded(added);
            info!(tag, "Wi-Fi Direct discovery stopped");
        }).ok();
        Self { stop, worker }
    }
}

impl Drop for P2pDeviceWatch {
    fn drop(&mut self) {
        self.stop.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// `Windows.Devices.WiFiDirect` 是否可枚举（只用于诊断）。
///
/// 枚举要等系统的 P2P 发现周期：本机实测 `FindAllAsyncAqsFilter` 约 5.2 s，
/// 放到快照路径上会直接卡住 UI。因此首次调用只启动一次后台探测，未完成前
/// 返回 `false`。
#[derive(Default)]
pub(super) struct WinrtP2pProbe {
    // 0 = 未完成，1 = 可枚举，2 = 不可用。
    state: std::sync::Arc<std::sync::atomic::AtomicU8>,
    started: std::sync::atomic::AtomicBool,
}

impl WinrtP2pProbe {
    pub fn available(&self) -> bool {
        let current = self.state.load(Ordering::Relaxed);
        if current != 0 {
            return current == 1;
        }
        if !self.started.swap(true, Ordering::Relaxed) {
            let state = self.state.clone();
            let spawned = std::thread::Builder::new()
                .name("xiaomi-winrt-p2p-probe".to_owned())
                .spawn(move || {
                    let available = winrt_p2p_probe_blocking();
                    state.store(
                        if available { 1 } else { 2 },
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    debug!(
                        available,
                        "Windows.Devices.WiFiDirect enumeration probe finished"
                    );
                });
            if spawned.is_err() {
                self.state.store(2, Ordering::Relaxed);
            }
        }
        false
    }
}

/// 阻塞执行 WinRT P2P 设备枚举；返回异步操作是否成功，不代表发现到具体设备。
fn winrt_p2p_probe_blocking() -> bool {
    use windows::Devices::Enumeration::DeviceInformation;
    use windows::Devices::WiFiDirect::WiFiDirectDevice;

    crate::com::ensure_com_initialized();
    let Ok(selector) = WiFiDirectDevice::GetDeviceSelector() else {
        return false;
    };
    DeviceInformation::FindAllAsyncAqsFilter(&selector)
        .and_then(|operation| operation.join())
        .is_ok()
}

/// 将 GUID 格式化为小写、连字符分隔且不带花括号的字符串（仅用于日志/诊断）。
pub fn guid_to_string(guid: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 6 GHz 与 2.4 GHz 重叠的信道号必须按 BSS 中心频率保留实际频段。
    #[test]
    fn bss_center_frequency_preserves_overlapping_channel_band() {
        assert_eq!(frequency_mhz_from_khz(5_955_000), Some(5955));
        assert_eq!(frequency_mhz_from_khz(2_412_000), Some(2412));
        assert_eq!(frequency_mhz_from_khz(0), None);
    }

    /// 确认 XML profile 中的 SSID 与密码正确转义。
    #[test]
    fn profile_xml_escapes_credentials() {
        let xml = profile_xml(
            "xiaomi-p2p-gc-test",
            "DIRECT-ab-x&y",
            "p\"w",
            Security::Wpa2PskAes,
        );
        assert!(xml.contains("<name>DIRECT-ab-x&amp;y</name>"));
        assert!(xml.contains("<keyMaterial>p&quot;w</keyMaterial>"));
        assert!(xml.contains("<authentication>WPA2PSK</authentication>"));
    }

    /// 确认非 ASCII SSID 使用字节十六进制表示。
    #[test]
    fn non_ascii_ssid_uses_hex_element() {
        let xml = profile_xml(
            "xiaomi-p2p-gc-test",
            "直连-测试",
            "pw",
            Security::Wpa2PskAes,
        );
        assert!(xml.contains("<hex>"), "expected hex SSID: {xml}");
        assert!(!xml.contains("<name>直连"));
    }

    /// 探测必须快速返回，且不能因为「没有无线网卡」而 panic。
    #[test]
    fn probe_returns_quickly_on_any_hardware() {
        let started = Instant::now();
        let status = probe();
        let elapsed = started.elapsed();
        println!("probe -> {status:?} in {elapsed:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "probe took {elapsed:?}, should be a cheap enumeration"
        );
        assert!(!status.state_str().is_empty());
    }

    /// 双网卡机器应优先用空闲网卡加入 P2P，让主网卡继续联网。
    #[test]
    fn pick_interface_prefers_idle_adapter() {
        let connected = WlanInterface {
            guid: GUID::zeroed(),
            description: "Intel(R) Wi-Fi 6 AX201 160MHz".to_owned(),
            connected: true,
            ready: true,
        };
        let idle = WlanInterface {
            guid: GUID::zeroed(),
            description: "Realtek USB WLAN".to_owned(),
            connected: false,
            ready: true,
        };
        let picked = pick_interface(&[connected.clone(), idle.clone()]).expect("interface");
        assert_eq!(picked.description, idle.description);

        // 只有一张时仍然选它（单网卡机器只能切换）。
        let picked = pick_interface(&[connected.clone()]).expect("interface");
        assert_eq!(picked.description, connected.description);

        // 未就绪的网卡不参与选择。
        let not_ready = WlanInterface {
            ready: false,
            ..idle.clone()
        };
        assert_eq!(
            pick_interface(&[not_ready]).map(|interface| interface.description),
            None
        );
    }

    /// 优先使用手机声明的 KCP 网段，其次回退到 `local_ip`。
    #[test]
    fn declared_subnet_prefers_kcp_server() {
        let mut cfg = P2pJoinConfig {
            ssid: "DIRECT-ab".to_owned(),
            pwd: "pw".to_owned(),
            auth_type: 0,
            band_type: 0,
            channel: 0,
            peer_ipv4: Some("10.20.30.1".parse().unwrap()),
            local_ip: "10.20.99.2".to_owned(),
            mac_addr: String::new(),
        };
        assert_eq!(declared_subnet(&cfg), Some([10, 20, 30]));
        cfg.peer_ipv4 = None;
        assert_eq!(declared_subnet(&cfg), Some([10, 20, 99]));
        cfg.local_ip = String::new();
        assert_eq!(declared_subnet(&cfg), None);
    }

    /// 仅从指定 WLAN 接口选地址；优先声明网段，不能被另一张同网段网卡或有线地址替代。
    #[test]
    fn declared_subnet_is_preferred_on_joined_interface() {
        let adapters = [
            AdapterAddress {
                is_wireless: true,
                is_up: true,
                if_type: IF_TYPE_IEEE80211,
                interface_luid: 1,
                friendly_name: "WLAN".to_owned(),
                description: "Joined Wi-Fi".to_owned(),
                mac: "00:11:22:33:44:55".to_owned(),
                ipv4: vec![Ipv4Addr::new(192, 168, 49, 2), Ipv4Addr::new(10, 20, 30, 5)],
            },
            AdapterAddress {
                is_wireless: true,
                is_up: true,
                if_type: IF_TYPE_IEEE80211,
                interface_luid: 2,
                friendly_name: "WLAN 2".to_owned(),
                description: "Other Wi-Fi".to_owned(),
                mac: "00:11:22:33:44:66".to_owned(),
                ipv4: vec![Ipv4Addr::new(10, 20, 30, 9), Ipv4Addr::new(192, 168, 49, 3)],
            },
            AdapterAddress {
                is_wireless: false,
                is_up: true,
                if_type: 6,
                interface_luid: 3,
                friendly_name: "Ethernet".to_owned(),
                description: "Ethernet".to_owned(),
                mac: "00:11:22:33:44:77".to_owned(),
                ipv4: vec![Ipv4Addr::new(10, 20, 30, 7)],
            },
        ];
        assert_eq!(
            select_p2p_ipv4(&adapters, 1, Some([10, 20, 30])),
            Some(Ipv4Addr::new(10, 20, 30, 5))
        );
        assert_eq!(
            select_p2p_ipv4(&adapters, 1, None),
            Some(Ipv4Addr::new(192, 168, 49, 2))
        );
        assert_eq!(
            select_p2p_ipv4(&adapters, 1, Some([10, 20, 40])),
            Some(Ipv4Addr::new(192, 168, 49, 2))
        );
        assert_eq!(
            select_p2p_ipv4(&adapters, 2, Some([10, 20, 30])),
            Some(Ipv4Addr::new(10, 20, 30, 9))
        );
        assert_eq!(select_p2p_ipv4(&adapters, 4, None), None);
    }

    #[test]
    fn cancelled_or_released_association_never_disconnects_another_profile() {
        assert!(!should_cancel_association(false, None, "fixture-temp"));
        assert!(should_cancel_association(true, None, "fixture-temp"));
        assert!(should_cancel_association(
            true,
            Some("fixture-temp"),
            "fixture-temp"
        ));
        assert!(!should_cancel_association(
            true,
            Some("fixture-other"),
            "fixture-temp"
        ));
    }

    #[test]
    fn pre_connect_recheck_aborts_on_newly_connected_or_switched_user_wifi() {
        // 初始空闲、关联前仍空闲：允许继续进入 will_associate()
        assert!(!should_abort_before_wlan_connect(
            "DIRECT-fixture",
            "xiaomi-p2p-gc-1",
            None,
            None,
        ));
        // 初始空闲、写 profile 期间用户连上了家庭 Wi-Fi：必须在 WlanConnect 前中止
        assert!(should_abort_before_wlan_connect(
            "DIRECT-fixture",
            "xiaomi-p2p-gc-1",
            None,
            Some(("fixture-home", "fixture-home")),
        ));
        // 初始连在旧网 A、关联前仍连在旧网 A（例如 AllowSwitch 授权切网）：不误中止
        assert!(!should_abort_before_wlan_connect(
            "DIRECT-fixture",
            "xiaomi-p2p-gc-1",
            Some(("fixture-old", "fixture-old")),
            Some(("fixture-old", "fixture-old")),
        ));
        // 初始连在旧网 A、写 profile 期间用户主动切到新网 B：必须在 WlanConnect 前中止
        assert!(should_abort_before_wlan_connect(
            "DIRECT-fixture",
            "xiaomi-p2p-gc-1",
            Some(("fixture-old", "fixture-old")),
            Some(("fixture-new", "fixture-new")),
        ));
        // 已连上目标 GO：不中止
        assert!(!should_abort_before_wlan_connect(
            "DIRECT-fixture",
            "xiaomi-p2p-gc-1",
            None,
            Some(("DIRECT-fixture", "xiaomi-p2p-gc-1")),
        ));
    }

    #[test]
    fn stopped_generation_does_not_wait_for_association_poll() {
        let stop = StopToken::default();
        stop.request_stop();
        assert!(!wait_or_stop(&stop, Duration::from_secs(10)));
    }
    /// 手动回归（会动本机 WLAN 配置，默认忽略）：
    /// 目标 SSID 不存在时，加入必须在预算内失败、分类正确、写入的临时 profile 被删掉。
    ///
    /// ```text
    /// cargo test --bin xiaomi_interconnect join_attempt_without_group \
    ///     -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "needs a real Wi-Fi adapter and writes to the WLAN profile store"]
    fn join_attempt_without_group_fails_cleanly() {
        let cfg = P2pJoinConfig {
            ssid: "DIRECT-omp-nonexistent-p2p".to_owned(),
            pwd: "12345678".to_owned(),
            auth_type: 0,
            band_type: 0,
            channel: 2412,
            peer_ipv4: Some("192.168.49.1".parse().unwrap()),
            local_ip: String::new(),
            mac_addr: String::new(),
        };

        use interconnect_core::driver_api::wifi_p2p::WifiP2pDriver;
        let driver = super::super::WindowsWifiP2pDriver::default();
        let (attempts_before, _) = driver.join_stats();
        let started = Instant::now();
        let outcome = driver.join_group(&cfg, StopToken::default());
        let elapsed = started.elapsed();
        println!(
            "join outcome -> {:?} in {elapsed:?}",
            outcome.as_ref().err()
        );

        assert!(outcome.is_err(), "joining a nonexistent group must fail");
        assert!(
            elapsed < Duration::from_secs(15),
            "join took {elapsed:?}, must stay inside the phone's 15 s window"
        );

        // 诊断记录必须写明这次尝试与分类。
        let record = driver.last_join().expect("join record");
        assert_eq!(record.ssid, cfg.ssid);
        assert_ne!(record.result, P2pJoinResult::Ok);
        assert!(driver.join_stats().0 > attempts_before);

        // 临时 profile 必须被清理，否则会一直留在首选网络列表里。
        let profiles = std::process::Command::new("netsh")
            .args(["wlan", "show", "profiles"])
            .output()
            .expect("netsh wlan show profiles");
        let listing = String::from_utf8_lossy(&profiles.stdout);
        let process_prefix = format!("{PROFILE_NAME}-{}", std::process::id());
        assert!(
            !listing.contains(&process_prefix),
            "temporary profile prefix {process_prefix} leaked:\n{listing}"
        );
    }
}
