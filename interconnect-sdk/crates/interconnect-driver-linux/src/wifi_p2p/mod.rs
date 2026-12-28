//! Linux 原生 Wi-Fi P2P 驱动，组合 `nl80211` 并发后端与 `nmcli` 传统入组后端。

mod client_request;
mod concurrent_go;
mod native;
mod nl80211;
mod p2p_client;

use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEFAULT_P2P_CLIENT_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 2);
const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct ConcurrencyProbe {
    at: Instant,
    primary: String,
    caps: WifiConcurrencyCapabilities,
    client: Option<nl80211::ClientMode>,
}

/// 驱动实例持有并发后端、能力快照、扫描抑制开关与诊断记录。
#[derive(Default)]
pub struct LinuxWifiP2pDriver {
    diagnostics: P2pDiagnostics,
    concurrent: concurrent_go::ConcurrentP2pBackend,
    background_scan_suppressed: AtomicBool,
    cached_concurrency: Mutex<Option<ConcurrencyProbe>>,
}

impl LinuxWifiP2pDriver {
    /// 查询本机 Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        self.diagnostics.status(linux_probe)
    }

    /// 返回最近一次加入 P2P 组的诊断记录。
    pub fn last_join(&self) -> Option<P2pJoinRecord> {
        self.diagnostics.last_join()
    }

    /// 返回 `(累计加入尝试次数, 累计失败次数)`。
    pub fn join_stats(&self) -> (u64, u64) {
        self.diagnostics.join_stats()
    }

    fn concurrency_probe(&self) -> ConcurrencyProbe {
        let mut cache = self.cached_concurrency.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(probe) = cache.as_ref().filter(|entry| entry.at.elapsed() < PROBE_CACHE_TTL) {
            return probe.clone();
        }
        let status = self.status();
        let primary = status.interface();
        let (direct, native) = p2p_client::probe(primary);
        let (caps, client) = nl80211::probe_concurrency_capabilities(Some(primary), direct, native);
        match client {
            Some(nl80211::ClientMode::P2p) => tracing::debug!("Linux 原生 P2P 客户端可申请单次系统授权"),
            Some(nl80211::ClientMode::Managed) => tracing::debug!("Linux 并发客户端可使用独立 managed 接口"),
            None if !native && !direct => tracing::debug!("Linux 并发客户端缺少可用的独立接口后端或系统授权"),
            None => tracing::debug!("Linux 无线接口组合不支持当前客户端后端"),
        }
        let probe = ConcurrencyProbe { at: Instant::now(), primary: primary.into(), caps, client };
        *cache = Some(probe.clone());
        probe
    }
}

impl WifiP2pDriver for LinuxWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        let mut caps = match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        };
        if caps.join_legacy_ap && self.concurrency_capabilities().sta_go.is_usable_for_concurrent() {
            caps.host_autonomous_go = true;
        }
        caps
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        let (mac_addr, frequency_mhz, detected_iface) = linux_wifi_mac_and_freq();
        let status = self.status();
        let iface_name = if !status.interface().is_empty() {
            Some(status.interface().to_owned())
        } else if !detected_iface.is_empty() {
            Some(detected_iface)
        } else {
            None
        };
        let state = iface_name
            .as_deref()
            .map(nl80211::query_interface_connection_state)
            .unwrap_or(WifiConnectionState::Unknown);
        let interface = if !status.interface_guid().is_empty() {
            Some(NetworkInterfaceId(status.interface_guid().to_string()))
        } else {
            iface_name.map(NetworkInterfaceId)
        };
        Some(WifiInterfaceInfo {
            state,
            mac_addr,
            frequency_mhz,
            interface,
        })
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        self.concurrency_probe().caps
    }

    fn concurrent_join_requires_prompt(&self) -> bool {
        self.concurrency_probe().client == Some(nl80211::ClientMode::P2p)
    }

    fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        match action {
            P2pAction::HostAutonomousGo => {
                !self.concurrency_capabilities().sta_go.is_usable_for_concurrent()
            }
            P2pAction::JoinConcurrentGc => {
                !self.concurrency_capabilities().sta_gc.is_usable_for_concurrent()
            }
            P2pAction::JoinLegacySwitchSta => self
                .live_wifi_association()
                .is_none_or(|info| info.state != WifiConnectionState::Disconnected),
        }
    }

    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        let status = self.status();
        let iface = (!status.interface().is_empty()).then_some(status.interface());
        nl80211::snapshot_primary_network(iface)
    }

    fn set_background_scan_suppressed(&self, suppressed: bool) {
        self.background_scan_suppressed
            .store(suppressed, Ordering::Release);
    }

    fn is_background_scan_suppressed(&self) -> bool {
        self.background_scan_suppressed.load(Ordering::Acquire)
    }

    fn invalidate_probe_cache(&self) {
        self.diagnostics.invalidate_cache();
        if let Ok(mut cache) = self.cached_concurrency.lock() {
            *cache = None;
        }
    }

    fn host_group(
        &self,
        cfg: &P2pHostConfig,
        stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        let caps = self.concurrency_capabilities();
        self.diagnostics.host_recorded(cfg, stop, |cfg, stop| {
            self.concurrent.host_group(cfg, &caps, stop.clone())
        })
    }

    fn join_concurrent_group(
        &self,
        cfg: &P2pJoinConfig,
        stop: StopToken,
        active: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        anyhow::ensure!(active(), "并发入组许可已撤销");
        let probe = self.concurrency_probe();
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            anyhow::ensure!(active(), "并发入组许可已撤销");
            match probe.client {
                Some(nl80211::ClientMode::P2p) => p2p_client::join(
                    cfg, &probe.primary, probe.caps.multi_channel.is_usable_for_concurrent(), stop, active,
                ),
                Some(nl80211::ClientMode::Managed) => self.concurrent.join_concurrent_group(
                    cfg, &probe.primary, stop, active,
                ),
                None => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "并发入组后端已不可用").into()),
            }
        })
    }

    fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
        let info = self.local_wifi_info()?;
        let iface_name = info
            .interface
            .as_ref()
            .map(|id| id.0.as_str())
            .filter(|s| !s.is_empty());
        if let Some((state, ssid)) = iface_name.and_then(nl80211::query_live_iw_link) {
            let connected_ssid = if state == WifiConnectionState::Connected {
                ssid.or_else(|| {
                    crate::network::preferred_lan_ssid().filter(|s| !s.trim().is_empty())
                })
            } else {
                None
            };
            return Some(LiveWifiAssociation {
                state,
                connected_ssid,
                interface: info.interface,
            });
        }
        let connected_ssid = (info.state == WifiConnectionState::Connected)
            .then(crate::network::preferred_lan_ssid)
            .flatten()
            .filter(|s| !s.trim().is_empty());
        Some(LiveWifiAssociation {
            state: info.state,
            connected_ssid,
            interface: info.interface,
        })
    }

    fn join_group(&self, cfg: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
        self.join_group_staged(cfg, stop, &|| true, &|| true)
    }

    fn join_group_while(
        &self,
        cfg: &P2pJoinConfig,
        stop: StopToken,
        active: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        self.join_group_staged(cfg, stop, active, active)
    }

    fn join_group_staged(
        &self,
        cfg: &P2pJoinConfig,
        stop: StopToken,
        active: &dyn Fn() -> bool,
        will_associate: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        stop.check()?;
        anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            let (local_addr, interface, guard) =
                native::connect_staged(cfg, stop, active, will_associate)?;
            Ok(P2pAssociation {
                local_addr: local_addr.into(),
                interface: NetworkInterfaceId(interface),
                guard: Box::new(guard),
            })
        })
    }
}

/// 串行化本 crate 内涉及全局 `P2pSessionToken` 的单测，避免并行执行互相撞锁。
#[cfg(test)]
pub(super) static TEST_SESSION_TOKEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_interface_lease_is_exclusive_and_released() {
        let _lock = super::TEST_SESSION_TOKEN_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let token = P2pSessionToken::acquire().unwrap();
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }

    #[test]
    fn background_scan_suppression_flag_toggles_cleanly() {
        let driver = LinuxWifiP2pDriver::default();
        assert!(!driver.is_background_scan_suppressed());
        driver.set_background_scan_suppressed(true);
        assert!(driver.is_background_scan_suppressed());
        driver.set_background_scan_suppressed(false);
        assert!(!driver.is_background_scan_suppressed());
    }
}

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
    let interface = nl80211::find_primary_wireless_interface().unwrap_or_default();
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
            host_autonomous_go: false,
        },
    }
}

fn linux_wifi_mac_and_freq() -> (String, u32, String) {
    let mut wifi_mac = String::new();
    let mut wifi_iface = String::new();
    if let Some(iface) = nl80211::find_primary_wireless_interface() {
        if let Ok(addr) = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")) {
            let trimmed = addr.trim().to_ascii_uppercase();
            if !trimmed.is_empty() && trimmed != "00:00:00:00:00:00" {
                wifi_mac = trimmed;
            }
        }
        wifi_iface = iface;
    }
    let freq_mhz = (!wifi_iface.is_empty())
        .then(|| nl80211::read_interface_frequency_mhz(&wifi_iface))
        .flatten()
        .unwrap_or(2437);
    (wifi_mac, freq_mhz, wifi_iface)
}
