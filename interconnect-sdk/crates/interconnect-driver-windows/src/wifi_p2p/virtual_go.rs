//! Windows Wi-Fi Direct 虚拟网卡 Autonomous GO 建组后端。
//!
//! 通过 WinRT `WiFiDirectAdvertisementPublisher`（Autonomous GO + LegacySettings）与
//! `WiFiDirectConnectionListener` 在 Wi-Fi Direct 虚拟网卡上拉起临时热点，
//! 避免切换主物理 Wi-Fi 网卡。启动后通过 IP Helper 轮询虚拟网卡地址，
//! 若在超时内仅获得 `169.254.0.0/16` APIPA 地址或被系统 `Aborted`（如移动热点冲突、射频不可用），
//! 立即停止广播并返回错误，由上层会话无缝回退至 `wlanapi` 客户端入组路径。

use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// IEEE 802.11 无线接口类型码（与 Win32 `IF_TYPE_IEEE80211` 一致，供跨平台纯逻辑使用）。
pub(crate) const IF_TYPE_IEEE80211_CODE: u32 = 71;

/// Windows ICS / 移动热点默认 `/24` 网段前缀（`192.168.137.0/24`）。
const WINDOWS_ICS_SUBNET: [u8; 3] = [192, 168, 137];

/// 判断 IPv4 地址是否落入 Windows ICS / 移动热点默认 `192.168.137.0/24` 网段。
fn is_ics_subnet(ip: Ipv4Addr) -> bool {
    ip.octets()[..3] == WINDOWS_ICS_SUBNET
}

/// 检查是否存在处于 Up 状态的非虚拟适配器占用 `192.168.137.0/24`（如 Hyper-V / WSL2 / ICS）。
///
/// 命中时说明系统 ICS 默认网段已被其他网络功能占用，强行拉起虚拟 GO 容易触发冲突或路由异常。
pub(crate) fn has_non_virtual_ics_subnet_conflict(
    candidates: &[VirtualAdapterCandidate],
) -> bool {
    candidates.iter().any(|candidate| {
        candidate.is_up
            && !is_virtual_direct_adapter(&candidate.friendly_name, &candidate.description)
            && candidate.ipv4_addrs.iter().copied().any(is_ics_subnet)
    })
}

/// 随机凭据生成计数器，避免同一纳秒内并发调用产生相同输出。
static CREDENTIAL_NONCE: AtomicU64 = AtomicU64::new(0);

/// IP Helper 枚举出的适配器快照（纯数据，便于跨平台单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VirtualAdapterCandidate {
    /// 系统网卡友好名（例如 `本地连接* 12`）。
    pub friendly_name: String,
    /// 网卡描述（例如 `Microsoft Wi-Fi Direct Virtual Adapter #2`）。
    pub description: String,
    /// 接口运行状态是否为 Up（`IfOperStatusUp`）。
    pub is_up: bool,
    /// 接口类型码（如 `71` 表示 IEEE 802.11）。
    pub if_type: u32,
    /// 该适配器当前绑定的非回环 IPv4 地址列表。
    pub ipv4_addrs: Vec<Ipv4Addr>,
    /// 大写冒号分隔的物理 MAC 地址；无法获取时为空串。
    pub mac_addr: String,
}

/// 生成符合 Wi-Fi Direct Legacy GO 约束的 `(ssid, passphrase)`。
///
/// - SSID 必须以 `"DIRECT-"` 开头且字节长度不超过 32；不满足时生成 `DIRECT-XM-<4 位大写字母数字>`。
/// - WPA2 口令必须是 8..=63 字节的 ASCII 可打印字符且非全空白；不满足时生成 12 位随机字母数字。
pub(crate) fn generate_go_credentials(
    preferred_ssid: &str,
    preferred_passphrase: &str,
) -> (String, String) {
    let trimmed_ssid = preferred_ssid.trim();
    let ssid = if trimmed_ssid.starts_with("DIRECT-")
        && trimmed_ssid.len() > "DIRECT-".len()
        && trimmed_ssid.len() <= 32
        && trimmed_ssid
            .bytes()
            .all(|byte| (0x20..=0x7e).contains(&byte))
    {
        trimmed_ssid.to_owned()
    } else {
        format!("DIRECT-XM-{}", random_ascii(4, b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"))
    };

    let passphrase = if (8..=63).contains(&preferred_passphrase.len())
        && !preferred_passphrase.trim().is_empty()
        && preferred_passphrase
            .bytes()
            .all(|byte| (0x20..=0x7e).contains(&byte))
    {
        preferred_passphrase.to_owned()
    } else {
        random_ascii(
            12,
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
        )
    };

    (ssid, passphrase)
}

/// 使用标准库 `RandomState` 与时间戳混合生成定长 ASCII 随机串（不依赖平台 crate）。
fn random_ascii(len: usize, alphabet: &[u8]) -> String {
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        let mut hasher = RandomState::new().build_hasher();
        let now_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let nonce = CREDENTIAL_NONCE.fetch_add(1, Ordering::Relaxed);
        hasher.write_u128(now_nanos);
        hasher.write_u64(nonce);
        let idx = (hasher.finish() as usize) % alphabet.len();
        out.push(alphabet[idx] as char);
    }
    out
}

/// 判断给定 IPv4 地址是否可作为 Windows Wi-Fi Direct 虚拟 GO 网关地址。
///
/// 明确拒绝未指定 (`0.0.0.0`)、回环 (`127.0.0.0/8`)、APIPA 链路本地 (`169.254.0.0/16`)、
/// 组播与广播地址，仅接受有效的私网单播 IPv4（如 `192.168.137.1`、`192.168.x.x`、`10.x.x.x`、`172.16..=31.x.x`）。
pub(crate) fn is_usable_virtual_go_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && ip.is_private()
}

/// 按名称或描述判断网卡是否为 Windows Wi-Fi Direct / Hosted Network 虚拟适配器。
pub(crate) fn is_virtual_direct_adapter(friendly_name: &str, description: &str) -> bool {
    let matches = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("wi-fi direct virtual adapter")
            || lower.contains("hosted network virtual adapter")
    };
    matches(description) || matches(friendly_name)
}

/// 从网卡候选中选出已就绪的虚拟 GO 网关 IPv4、接口名与 MAC。
///
/// 匹配策略：
/// 1. 优先匹配处于 Up 状态的 Wi-Fi Direct / Hosted Network 虚拟适配器：
///    要求其拥有通过 `is_usable_virtual_go_ipv4` 校验的 IPv4，且不在 `pre_existing_ips` 中；
///    仅当非虚拟适配器未占用 `192.168.137.1` 且无非虚拟 `192.168.137.0/24` 冲突时，
///    才允许专用虚拟适配器复用其既有 `192.168.137.1` 网关地址。
/// 2. 其次匹配新上线且处于 Up 状态的 IEEE 802.11 接口，要求其拥有不在 `pre_existing_ips` 中的有效私网 IPv4。
/// 3. 若虚拟适配器仅有 `169.254.x.x` APIPA 地址或未上线，必须返回 `None`，以便上层超时后按策略处理。
pub(crate) fn select_virtual_go_adapter_ipv4(
    candidates: &[VirtualAdapterCandidate],
    pre_existing_ips: &HashSet<Ipv4Addr>,
) -> Option<(Ipv4Addr, String, String)> {
    let interface_label = |candidate: &VirtualAdapterCandidate| -> String {
        if !candidate.friendly_name.is_empty() {
            candidate.friendly_name.clone()
        } else {
            candidate.description.clone()
        }
    };

    // 建组前已存在的非虚拟网卡若占用了 192.168.137.0/24（已记录在 pre_existing_ips），
    // 或轮询期间存在处于 Up 状态的非无线（if_type != 71）非虚拟网卡占用 192.168.137.0/24（如 Hyper-V/WSL），
    // 均判定为 ICS 子网冲突；但不得将建组后新上线、采用本地化描述的无线虚拟网卡（if_type == 71 且 IP 不在 pre_existing_ips）误判为自身冲突。
    let non_virtual_ics_conflict = pre_existing_ips.iter().copied().any(is_ics_subnet)
        || candidates.iter().any(|candidate| {
            candidate.is_up
                && candidate.if_type != IF_TYPE_IEEE80211_CODE
                && !is_virtual_direct_adapter(&candidate.friendly_name, &candidate.description)
                && candidate.ipv4_addrs.iter().copied().any(is_ics_subnet)
        });

    // 优先检查专用的 Wi-Fi Direct / Hosted Network 虚拟适配器。
    for candidate in candidates.iter().filter(|c| {
        c.is_up && is_virtual_direct_adapter(&c.friendly_name, &c.description)
    }) {
        if let Some(&ip) = candidate.ipv4_addrs.iter().find(|&&ip| {
            is_usable_virtual_go_ipv4(ip)
                && !pre_existing_ips.contains(&ip)
                && !(non_virtual_ics_conflict && is_ics_subnet(ip))
        }) {
            return Some((ip, interface_label(candidate), candidate.mac_addr.clone()));
        }
    }

    // 兼容本地化网卡描述：接受新出现且未复用既有主网卡 IP 的 Up 态无线接口。
    for candidate in candidates.iter().filter(|c| {
        c.is_up
            && c.if_type == IF_TYPE_IEEE80211_CODE
            && !is_virtual_direct_adapter(&c.friendly_name, &c.description)
    }) {
        if let Some(&ip) = candidate.ipv4_addrs.iter().find(|&&ip| {
            is_usable_virtual_go_ipv4(ip)
                && !pre_existing_ips.contains(&ip)
                && !(non_virtual_ics_conflict && is_ics_subnet(ip))
        }) {
            return Some((ip, interface_label(candidate), candidate.mac_addr.clone()));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Windows WinRT Autonomous GO 实现
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod winrt {
    use super::{
        generate_go_credentials, has_non_virtual_ics_subnet_conflict, is_virtual_direct_adapter,
        select_virtual_go_adapter_ipv4, VirtualAdapterCandidate,
    };
    use crate::wifi_p2p::{native, snapshot};
    use anyhow::{anyhow, bail};
    use interconnect_core::driver_api::wifi_p2p::PrimaryNetworkSnapshot;
    use interconnect_core::driver_api::wifi_p2p::{
        NetworkInterfaceId, P2pHostConfig, P2pHostedGroup, P2pJoinGuard, P2pSessionToken,
    };
    use interconnect_core::driver_api::StopToken;
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};
    use windows::core::HSTRING;
    use windows::Devices::WiFiDirect::{
        WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
        WiFiDirectAdvertisementPublisherStatus,
        WiFiDirectAdvertisementPublisherStatusChangedEventArgs, WiFiDirectConnectionListener,
        WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice, WiFiDirectError,
    };
    use windows::Foundation::TypedEventHandler;
    use windows::Security::Credentials::PasswordCredential;

    /// 等待虚拟网卡获得非 APIPA IPv4 网关地址的总超时。
    const VIRTUAL_GO_READY_TIMEOUT: Duration = Duration::from_millis(2200);
    /// 轮询虚拟网卡地址与中止状态的间隔。
    const VIRTUAL_GO_POLL_INTERVAL: Duration = Duration::from_millis(80);

    /// 持有 WinRT Autonomous GO 广播器、连接监听器及已连接对端句柄的 RAII 守卫。
    ///
    /// 在 `Drop` 时移除事件回调、停止广播并关闭全部已连接的 `WiFiDirectDevice`，
    /// 避免虚拟网卡或系统 P2P 资源泄漏。
    struct WindowsVirtualGoGuard {
        ssid: String,
        publisher: WiFiDirectAdvertisementPublisher,
        status_token: Option<i64>,
        listener: WiFiDirectConnectionListener,
        connection_token: Option<i64>,
        connected_devices: Arc<Mutex<Vec<WiFiDirectDevice>>>,
        _session: P2pSessionToken,
    }

    impl P2pJoinGuard for WindowsVirtualGoGuard {}

    impl Drop for WindowsVirtualGoGuard {
        fn drop(&mut self) {
            if let Some(token) = self.status_token.take() {
                let _ = self.publisher.RemoveStatusChanged(token);
            }
            if let Some(token) = self.connection_token.take() {
                let _ = self.listener.RemoveConnectionRequested(token);
            }
            let _ = self.publisher.Stop();
            if let Ok(mut devices) = self.connected_devices.lock() {
                for device in devices.drain(..) {
                    let _ = device.Close();
                }
            }
            info!(ssid = %self.ssid, "Stopped Windows Wi-Fi Direct Autonomous GO virtual adapter");
        }
    }

    /// 探测当前进程是否能成功激活 WinRT `WiFiDirectAdvertisementPublisher`。
    pub(crate) fn winrt_advertisement_publisher_available() -> bool {
        crate::com::ensure_com_initialized();
        WiFiDirectAdvertisementPublisher::new().is_ok()
    }

    /// 通过 IP Helper 采集当前所有适配器快照，转换为 `VirtualAdapterCandidate`。
    fn snapshot_adapter_candidates() -> anyhow::Result<Vec<VirtualAdapterCandidate>> {
        let adapters = native::adapter_addresses()?;
        Ok(adapters
            .into_iter()
            .map(|adapter| VirtualAdapterCandidate {
                friendly_name: adapter.friendly_name,
                description: adapter.description,
                is_up: adapter.is_up,
                if_type: adapter.if_type,
                ipv4_addrs: adapter.ipv4,
                mac_addr: adapter.mac,
            })
            .collect())
    }

    /// 格式化 `WiFiDirectError` 便于日志与错误诊断。
    fn format_wifi_direct_error(error: WiFiDirectError) -> String {
        match error {
            WiFiDirectError::Success => "Success".to_owned(),
            WiFiDirectError::RadioNotAvailable => "RadioNotAvailable（无线射频不可用）".to_owned(),
            WiFiDirectError::ResourceInUse => {
                "ResourceInUse（P2P/移动热点资源被占用）".to_owned()
            }
            other => format!("WiFiDirectError({})", other.0),
        }
    }

    /// 拉起 Windows Wi-Fi Direct 虚拟网卡 Autonomous GO 并等待有效非 APIPA 网关地址就绪。
    pub(crate) fn host_autonomous_go(
        config: &P2pHostConfig,
        stop: StopToken,
        baseline: Option<&PrimaryNetworkSnapshot>,
    ) -> anyhow::Result<(P2pHostedGroup, Option<PrimaryNetworkSnapshot>)> {
        stop.check()?;
        let go_started = Instant::now();
        crate::com::ensure_com_initialized();
        tracing::info!(
            elapsed_ms = go_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：COM 初始化完成"
        );

        let lease_started = Instant::now();
        let session = P2pSessionToken::acquire()?;
        tracing::info!(
            elapsed_ms = lease_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：物理网卡会话锁获取完成"
        );
        // 步骤 1：持锁后复核基线是否可用。
        let snapshot_started = Instant::now();
        let primary_before = snapshot::baseline_for_go(baseline, snapshot::snapshot_primary_network);

        // 步骤 2：资源与子网冲突预检（拦截非虚拟适配器占用的 192.168.137.0/24 冲突）。
        let initial_candidates = snapshot_adapter_candidates().unwrap_or_default();
        tracing::info!(
            elapsed_ms = snapshot_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：主网基线与适配器预检完成"
        );
        if has_non_virtual_ics_subnet_conflict(&initial_candidates) {
            warn!("Detected non-virtual adapter occupying 192.168.137.0/24; aborting virtual GO");
            bail!(
                "检测到非虚拟网络适配器已占用 192.168.137.0/24（如 Hyper-V/WSL2/ICS/移动热点），为避免冲突拒绝拉起虚拟 GO"
            );
        }
        let pre_existing_ips: HashSet<Ipv4Addr> = initial_candidates
            .iter()
            .filter(|c| !is_virtual_direct_adapter(&c.friendly_name, &c.description))
            .flat_map(|c| c.ipv4_addrs.iter().copied())
            .collect();

        let (ssid, passphrase) =
            generate_go_credentials(&config.preferred_ssid, &config.preferred_passphrase);

        let winrt_cfg_started = Instant::now();
        let publisher = WiFiDirectAdvertisementPublisher::new()
            .map_err(|err| anyhow!("创建 WiFiDirectAdvertisementPublisher 失败: {err}"))?;
        let adv = publisher
            .Advertisement()
            .map_err(|err| anyhow!("读取 WiFiDirectAdvertisement 失败: {err}"))?;
        adv.SetIsAutonomousGroupOwnerEnabled(true)
            .map_err(|err| anyhow!("启用 AutonomousGroupOwner 失败: {err}"))?;
        adv.SetListenStateDiscoverability(
            WiFiDirectAdvertisementListenStateDiscoverability::Normal,
        )
        .map_err(|err| anyhow!("设置 ListenStateDiscoverability 失败: {err}"))?;

        let legacy = adv
            .LegacySettings()
            .map_err(|err| anyhow!("读取 WiFiDirectLegacySettings 失败: {err}"))?;
        legacy
            .SetIsEnabled(true)
            .map_err(|err| anyhow!("启用 LegacySettings 失败: {err}"))?;
        legacy
            .SetSsid(&HSTRING::from(&ssid))
            .map_err(|err| anyhow!("设置 LegacySettings SSID 失败: {err}"))?;
        let cred = PasswordCredential::CreatePasswordCredential(
            &HSTRING::from("xiaomi-interconnect"),
            &HSTRING::from("p2p-go"),
            &HSTRING::from(&passphrase),
        )
        .map_err(|err| anyhow!("构造 PasswordCredential 失败: {err}"))?;
        legacy
            .SetPassphrase(&cred)
            .map_err(|err| anyhow!("设置 LegacySettings Passphrase 失败: {err}"))?;
        tracing::info!(
            elapsed_ms = winrt_cfg_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：Publisher 与 LegacySettings 配置完成"
        );

        let cb_started = Instant::now();
        let listener = WiFiDirectConnectionListener::new()
            .map_err(|err| anyhow!("创建 WiFiDirectConnectionListener 失败: {err}"))?;
        let connected_devices: Arc<Mutex<Vec<WiFiDirectDevice>>> =
            Arc::new(Mutex::new(Vec::new()));
        let devices_for_cb = Arc::clone(&connected_devices);
        let connection_handler = TypedEventHandler::<
            WiFiDirectConnectionListener,
            WiFiDirectConnectionRequestedEventArgs,
        >::new(move |_sender, args| {
            let requested_at = Instant::now();
            info!("GO 客户端：收到 Windows ConnectionRequested 回调");
            let Some(args) = args.as_ref() else {
                warn!("GO 客户端：连接请求事件参数为空");
                return Ok(());
            };
            let request = match args.GetConnectionRequest() {
                Ok(req) => req,
                Err(err) => {
                    warn!(status = err.code().0, "GO 客户端：读取连接请求失败");
                    return Ok(());
                }
            };
            let device_id = request
                .DeviceInformation()
                .and_then(|info| info.Id())
                .ok();
            let _ = request.Close();
            let Some(device_id) = device_id else {
                warn!("GO 客户端：连接请求缺少设备标识");
                return Ok(());
            };
            let devices = Arc::clone(&devices_for_cb);
            let worker = std::thread::Builder::new()
                .name("xiaomi-p2p-go-accept".to_owned())
                .spawn(move || {
                    crate::com::ensure_com_initialized();
                    match WiFiDirectDevice::FromIdAsync(&device_id).and_then(|op| op.join()) {
                        Ok(device) => {
                            info!(
                                elapsed_ms = requested_at.elapsed().as_millis() as u64,
                                "GO 客户端：Windows 已接受 Wi-Fi Direct 连接"
                            );
                            if let Ok(mut list) = devices.lock() {
                                list.push(device);
                            }
                        }
                        Err(err) => {
                            warn!(
                                status = err.code().0,
                                elapsed_ms = requested_at.elapsed().as_millis() as u64,
                                "GO 客户端：Windows 接受连接失败"
                            );
                        }
                    }
                });
            if let Err(error) = worker {
                warn!(status = error.raw_os_error(), "GO 客户端：接入线程启动失败");
            }
            Ok(())
        });
        let connection_token = listener
            .ConnectionRequested(&connection_handler)
            .map_err(|err| anyhow!("注册 ConnectionRequested 回调失败: {err}"))?;

        let aborted = Arc::new(AtomicBool::new(false));
        let abort_reason: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let aborted_cb = Arc::clone(&aborted);
        let abort_reason_cb = Arc::clone(&abort_reason);
        let status_handler = TypedEventHandler::<
            WiFiDirectAdvertisementPublisher,
            WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
        >::new(move |_sender, args| {
            let Some(args) = args.as_ref() else {
                return Ok(());
            };
            if let Ok(status) = args.Status() {
                debug!(status = status.0, "GO 广播：Windows Publisher 状态变化");
                if status == WiFiDirectAdvertisementPublisherStatus::Aborted {
                    let err_text = args
                        .Error()
                        .map(format_wifi_direct_error)
                        .unwrap_or_else(|_| "Unknown".to_owned());
                    if let Ok(mut reason) = abort_reason_cb.lock() {
                        *reason = Some(err_text);
                    }
                    aborted_cb.store(true, Ordering::Release);
                }
            }
            Ok(())
        });
        let status_token = match publisher.StatusChanged(&status_handler) {
            Ok(token) => token,
            Err(err) => {
                let _ = listener.RemoveConnectionRequested(connection_token);
                bail!("注册 StatusChanged 回调失败: {err}");
            }
        };

        // 提前交由 RAII 守卫管理，确保 Start 失败、取消或轮询超时都能立即停止广播并反注册回调。
        let guard = WindowsVirtualGoGuard {
            ssid: ssid.clone(),
            publisher: publisher.clone(),
            status_token: Some(status_token),
            listener,
            connection_token: Some(connection_token),
            connected_devices,
            _session: session,
        };
        tracing::info!(
            elapsed_ms = cb_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：连接监听器与状态回调注册完成"
        );

        info!(%ssid, "Starting Windows Wi-Fi Direct Autonomous GO virtual adapter");
        let start_call_started = Instant::now();
        publisher
            .Start()
            .map_err(|err| anyhow!("启动 WiFiDirectAdvertisementPublisher 失败: {err}"))?;
        info!(
            elapsed_ms = start_call_started.elapsed().as_millis() as u64,
            "虚拟 GO 阶段：publisher.Start 调用返回"
        );

        let readiness_timeout = config.readiness_timeout.unwrap_or(VIRTUAL_GO_READY_TIMEOUT);
        let deadline = Instant::now() + readiness_timeout;
        loop {
            stop.check()?;

            if aborted.load(Ordering::Acquire) {
                let reason = abort_reason
                    .lock()
                    .ok()
                    .and_then(|r| r.clone())
                    .unwrap_or_else(|| "Aborted".to_owned());
                warn!(%ssid, %reason, "Windows Wi-Fi Direct Autonomous GO aborted by system");
                bail!("Windows Wi-Fi Direct Autonomous GO 被系统中止: {reason}");
            }
            if let Ok(WiFiDirectAdvertisementPublisherStatus::Aborted) = publisher.Status() {
                warn!(%ssid, "Windows Wi-Fi Direct Autonomous GO status is Aborted");
                bail!("Windows Wi-Fi Direct Autonomous GO 状态变为 Aborted");
            }

            if let Ok(candidates) = snapshot_adapter_candidates() {
                if let Some((local_addr, iface_name, mac_addr)) =
                    select_virtual_go_adapter_ipv4(&candidates, &pre_existing_ips)
                {
                    // 多信道并发时主网和 GO 可能不同频。只采信本次建组地址对应的接口。
                    let virtual_guid = snapshot::interface_guid_for_ipv4(local_addr);
                    let actual_frequency_mhz = virtual_guid
                        .as_ref()
                        .and_then(snapshot::hosted_virtual_go_frequency_mhz)
                        .unwrap_or(0);

                    // 步骤 7：复核主 Wi-Fi 仍处于 Connected 且默认路由出口未被虚拟网卡抢占。
                    let primary_after = snapshot::snapshot_primary_network();
                    let virtual_guid = virtual_guid.as_ref().map(native::guid_to_string);
                    if let Err(primary_err) = snapshot::verify_primary_network_intact(
                        primary_before.as_ref(),
                        primary_after.as_ref(),
                        virtual_guid.as_deref(),
                    ) {
                        warn!(%ssid, %local_addr, error = %primary_err, "Primary network check failed after virtual GO startup");
                        drop(guard);
                        return Err(primary_err.into());
                    }

                    info!(
                        %ssid,
                        %local_addr,
                        interface = %iface_name,
                        %mac_addr,
                        actual_frequency_mhz,
                        "Windows Wi-Fi Direct Autonomous GO virtual adapter ready"
                    );
                    let hosted = P2pHostedGroup {
                        ssid,
                        passphrase,
                        local_addr,
                        interface: NetworkInterfaceId(iface_name),
                        channel_or_freq: actual_frequency_mhz,
                        mac_addr,
                        guard: Box::new(guard),
                    };
                    return Ok((hosted, primary_after));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                warn!(
                    %ssid,
                    timeout_ms = readiness_timeout.as_millis() as u64,
                    "Windows Wi-Fi Direct virtual adapter did not acquire a usable non-APIPA IPv4 gateway"
                );
                bail!(
                    "Windows Wi-Fi Direct 虚拟网卡在 {:?} 内未获得有效非 APIPA IPv4 网关地址",
                    readiness_timeout
                );
            }
            let sleep_for = deadline
                .saturating_duration_since(now)
                .min(VIRTUAL_GO_POLL_INTERVAL);
            std::thread::sleep(sleep_for);
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use winrt::{host_autonomous_go, winrt_advertisement_publisher_available};

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(
        friendly_name: &str,
        description: &str,
        is_up: bool,
        if_type: u32,
        ipv4_addrs: Vec<Ipv4Addr>,
        mac_addr: &str,
    ) -> VirtualAdapterCandidate {
        VirtualAdapterCandidate {
            friendly_name: friendly_name.to_owned(),
            description: description.to_owned(),
            is_up,
            if_type,
            ipv4_addrs,
            mac_addr: mac_addr.to_owned(),
        }
    }

    #[test]
    fn select_virtual_go_adapter_ipv4_covers_selection_conflicts_apipa_and_localized_names() {
        let primary_sta = candidate(
            "WLAN",
            "Example Wi-Fi 6 Adapter",
            true,
            IF_TYPE_IEEE80211_CODE,
            vec![Ipv4Addr::new(192, 168, 1, 50)],
            "02:00:00:00:00:01",
        );
        let virtual_go = candidate(
            "Local Area Connection* 12",
            "Microsoft Wi-Fi Direct Virtual Adapter #2",
            true,
            IF_TYPE_IEEE80211_CODE,
            vec![Ipv4Addr::new(192, 168, 137, 1)],
            "02:00:00:00:00:02",
        );
        let hyperv_conflict = candidate(
            "vEthernet (WSL)",
            "Hyper-V Virtual Ethernet Adapter",
            true,
            6,
            vec![Ipv4Addr::new(192, 168, 137, 1)],
            "02:00:00:00:00:10",
        );
        let apipa_virtual = candidate(
            "Local Area Connection* 12",
            "Microsoft Wi-Fi Direct Virtual Adapter #2",
            true,
            IF_TYPE_IEEE80211_CODE,
            vec![Ipv4Addr::new(169, 254, 42, 17)],
            "02:00:00:00:00:02",
        );
        let down_virtual = candidate(
            "Local Area Connection* 12",
            "Microsoft Wi-Fi Direct Virtual Adapter #2",
            false,
            IF_TYPE_IEEE80211_CODE,
            vec![Ipv4Addr::new(192, 168, 137, 1)],
            "02:00:00:00:00:02",
        );
        let localized_virtual = candidate(
            "本地连接* 15",
            "本地化虚拟无线适配器",
            true,
            IF_TYPE_IEEE80211_CODE,
            vec![Ipv4Addr::new(192, 168, 137, 1)],
            "02:00:00:00:00:04",
        );

        let sta_pre: HashSet<Ipv4Addr> = [Ipv4Addr::new(192, 168, 1, 50)].into_iter().collect();
        let ics_conflict_pre: HashSet<Ipv4Addr> =
            [Ipv4Addr::new(192, 168, 137, 1)].into_iter().collect();
        let ics_other_pre: HashSet<Ipv4Addr> =
            [Ipv4Addr::new(192, 168, 137, 42)].into_iter().collect();

        assert!(!has_non_virtual_ics_subnet_conflict(&[virtual_go.clone()]));
        assert!(has_non_virtual_ics_subnet_conflict(&[
            hyperv_conflict.clone(),
            virtual_go.clone(),
        ]));

        let cases = [
            (
                "选择虚拟直连适配器 192.168.137.1",
                vec![primary_sta.clone(), virtual_go.clone()],
                &sta_pre,
                Some((
                    Ipv4Addr::new(192, 168, 137, 1),
                    "Local Area Connection* 12".to_owned(),
                    "02:00:00:00:00:02".to_owned(),
                )),
            ),
            (
                "允许专用虚拟适配器复用 192.168.137.1",
                vec![virtual_go.clone()],
                &sta_pre,
                Some((
                    Ipv4Addr::new(192, 168, 137, 1),
                    "Local Area Connection* 12".to_owned(),
                    "02:00:00:00:00:02".to_owned(),
                )),
            ),
            (
                "拒绝非虚拟 192.168.137.1 冲突",
                vec![hyperv_conflict, virtual_go.clone()],
                &ics_conflict_pre,
                None,
            ),
            (
                "pre_existing 含 192.168.137.1 时拒绝虚拟适配器",
                vec![virtual_go.clone()],
                &ics_conflict_pre,
                None,
            ),
            (
                "pre_existing 含 192.168.137.0/24 地址时拒绝虚拟适配器",
                vec![virtual_go],
                &ics_other_pre,
                None,
            ),
            ("拒绝主 STA 已有地址", vec![primary_sta.clone()], &sta_pre, None),
            (
                "拒绝 APIPA 169.254.x.x",
                vec![primary_sta.clone(), apipa_virtual],
                &sta_pre,
                None,
            ),
            ("拒绝未启用虚拟适配器", vec![down_virtual], &sta_pre, None),
            (
                "接受本地化名称的新无线虚拟接口",
                vec![primary_sta, localized_virtual],
                &sta_pre,
                Some((
                    Ipv4Addr::new(192, 168, 137, 1),
                    "本地连接* 15".to_owned(),
                    "02:00:00:00:00:04".to_owned(),
                )),
            ),
        ];

        for (label, candidates, pre_existing, expected) in cases {
            assert_eq!(
                select_virtual_go_adapter_ipv4(&candidates, pre_existing),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn is_usable_virtual_go_ipv4_filters_invalid_and_apipa() {
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::new(169, 254, 0, 1)));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::new(169, 254, 255, 254)));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::BROADCAST));
        assert!(!is_usable_virtual_go_ipv4(Ipv4Addr::new(203, 0, 113, 1)));

        assert!(is_usable_virtual_go_ipv4(Ipv4Addr::new(192, 168, 137, 1)));
        assert!(is_usable_virtual_go_ipv4(Ipv4Addr::new(192, 168, 49, 1)));
        assert!(is_usable_virtual_go_ipv4(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(is_usable_virtual_go_ipv4(Ipv4Addr::new(172, 16, 0, 1)));
    }

    #[test]
    fn generate_go_credentials_enforces_direct_prefix_and_passphrase_bounds() {
        let (ssid, pass) = generate_go_credentials("", "");
        assert!(ssid.starts_with("DIRECT-XM-"));
        assert!(ssid.len() <= 32);
        assert!((8..=63).contains(&pass.len()));
        assert!(pass.bytes().all(|b| b.is_ascii_alphanumeric()));

        // 非 DIRECT- 前缀或超长 SSID 必须回退到合法默认值。
        let (bad_prefix_ssid, short_pass) = generate_go_credentials("MyWifi", "short");
        assert!(bad_prefix_ssid.starts_with("DIRECT-XM-"));
        assert!((8..=63).contains(&short_pass.len()));

        let too_long_ssid = format!("DIRECT-{}", "A".repeat(40));
        let too_long_pass = "P".repeat(64);
        let (fallback_ssid, fallback_pass) = generate_go_credentials(&too_long_ssid, &too_long_pass);
        assert!(fallback_ssid.starts_with("DIRECT-XM-"));
        assert!(fallback_ssid.len() <= 32);
        assert!((8..=63).contains(&fallback_pass.len()));

        // 合法的偏好凭据应原样保留。
        let (kept_ssid, kept_pass) =
            generate_go_credentials("DIRECT-XM-TEST1", "ValidPassphrase123");
        assert_eq!(kept_ssid, "DIRECT-XM-TEST1");
        assert_eq!(kept_pass, "ValidPassphrase123");
    }
}
