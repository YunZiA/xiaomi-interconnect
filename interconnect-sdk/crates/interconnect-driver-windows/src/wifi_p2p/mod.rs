//! 原生 Wi-Fi P2P 驱动，通过 SDK 通用关联契约工作。

mod native;
mod pnp;
mod snapshot;
mod virtual_go;

use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 并发能力画像的默认缓存有效期。
const CONCURRENCY_CACHE_TTL: Duration = Duration::from_secs(60);

/// 驱动实例持有能力快照、诊断和关联记录。
#[derive(Default)]
pub struct WindowsWifiP2pDriver {
    disable_virtual_go: bool,
    diagnostics: P2pDiagnostics,
    wifi_state: Arc<Mutex<Option<(Instant, WifiConnectionState)>>>,
    mac_frequency: Arc<Mutex<Option<(Instant, String, u32)>>>,
    concurrency_cache: Arc<Mutex<Option<(Instant, WifiConcurrencyCapabilities)>>>,
    background_scan_suppressed: Arc<AtomicBool>,
    winrt_probe: native::WinrtP2pProbe,
}

fn clear_wifi_caches(
    wifi_state: &Mutex<Option<(Instant, WifiConnectionState)>>,
    mac_frequency: &Mutex<Option<(Instant, String, u32)>>,
) {
    if let Ok(mut guard) = wifi_state.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = mac_frequency.lock() {
        *guard = None;
    }
}

/// 在释放原生 P2P 入组守卫并触发原网络恢复后清空网卡状态与频率缓存。
struct CacheInvalidatingJoinGuard {
    inner: Option<native::P2pWlanGuard>,
    wifi_state: Arc<Mutex<Option<(Instant, WifiConnectionState)>>>,
    mac_frequency: Arc<Mutex<Option<(Instant, String, u32)>>>,
}

impl P2pJoinGuard for CacheInvalidatingJoinGuard {}

impl Drop for CacheInvalidatingJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        clear_wifi_caches(&self.wifi_state, &self.mac_frequency);
    }
}

impl WindowsWifiP2pDriver {
    /// 仅关闭本机建组，保留通过系统 WLAN 接口加入手机组的能力。
    pub fn without_virtual_go(mut self) -> Self {
        self.disable_virtual_go = true;
        self
    }

    /// 查询本机 `wlanapi` Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        let mut status = self.diagnostics.status(native::probe);
        if self.disable_virtual_go {
            if let P2pStatus::Ready { capabilities, .. } = &mut status {
                capabilities.host_autonomous_go = false;
            }
        }
        status
    }
    /// 返回最近一次加入 P2P 组的诊断记录。
    pub fn last_join(&self) -> Option<P2pJoinRecord> {
        self.diagnostics.last_join()
    }
    /// 返回 `(累计加入尝试次数, 累计失败次数)`。
    pub fn join_stats(&self) -> (u64, u64) {
        self.diagnostics.join_stats()
    }
    /// 非阻塞查询 `Windows.Devices.WiFiDirect` 设备枚举是否可用（仅用于诊断展示）。
    pub fn winrt_p2p_available(&self) -> bool {
        self.winrt_probe.available()
    }
}

impl WifiP2pDriver for WindowsWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        }
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        if let Ok(guard) = self.concurrency_cache.lock() {
            if let Some((at, caps)) = guard.as_ref() {
                if at.elapsed() < CONCURRENCY_CACHE_TTL {
                    return caps.clone();
                }
            }
        }
        let status = self.status();
        // WinRT 广播器可用仅映射为 Advertised，绝不在此直接置为 Verified。
        let winrt_go_available = matches!(
            &status,
            P2pStatus::Ready { capabilities, .. } if capabilities.host_autonomous_go
        );
        let caps = pnp::probe_concurrency_capabilities(
            status.interface(),
            status.interface_guid(),
            winrt_go_available,
        );
        if let Ok(mut guard) = self.concurrency_cache.lock() {
            *guard = Some((Instant::now(), caps.clone()));
        }
        caps
    }

    fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        match action {
            P2pAction::HostAutonomousGo => !matches!(
                self.concurrency_capabilities().sta_go,
                CapabilityState::Advertised | CapabilityState::Verified
            ),
            P2pAction::JoinConcurrentGc => !matches!(
                self.concurrency_capabilities().sta_gc,
                CapabilityState::Advertised | CapabilityState::Verified
            ),
            P2pAction::JoinLegacySwitchSta => self
                .live_wifi_association()
                .is_none_or(|info| info.state != WifiConnectionState::Disconnected),
        }
    }

    fn switches_primary_wifi(&self) -> bool {
        self.switches_primary_wifi_for(P2pAction::HostAutonomousGo)
    }

    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        snapshot::snapshot_primary_network()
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
        clear_wifi_caches(&self.wifi_state, &self.mac_frequency);
        if let Ok(mut guard) = self.concurrency_cache.lock() {
            *guard = None;
        }
    }

    fn host_group(
        &self,
        config: &P2pHostConfig,
        stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        anyhow::ensure!(!self.disable_virtual_go, "已停用 Windows 本地建组");
        virtual_go::host_autonomous_go(config, stop)
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        let (mac_addr, frequency_mhz) = native::wifi_mac_and_freq(&self.mac_frequency);
        let state = native::wlan_connection_state(&self.wifi_state);
        let status = self.status();
        let interface = if !status.interface_guid().is_empty() {
            Some(NetworkInterfaceId(status.interface_guid().to_string()))
        } else if !status.interface().is_empty() {
            Some(NetworkInterfaceId(status.interface().to_string()))
        } else {
            None
        };
        Some(WifiInterfaceInfo {
            state,
            mac_addr,
            frequency_mhz,
            interface,
        })
    }

    fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
        let (state, connected_ssid, interface) = native::live_wlan_association(&self.wifi_state);
        Some(LiveWifiAssociation {
            state,
            connected_ssid,
            interface: interface.map(NetworkInterfaceId),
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
        clear_wifi_caches(&self.wifi_state, &self.mac_frequency);
        stop.check()?;
        anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
        let wifi_state = Arc::clone(&self.wifi_state);
        let mac_frequency = Arc::clone(&self.mac_frequency);
        let suppress_scan = self.is_background_scan_suppressed();
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            let (local_addr, interface, guard) = native::join_staged(
                cfg,
                stop,
                suppress_scan,
                Some(&wifi_state),
                active,
                will_associate,
            )?;
            // 入组切换 BSS 后立即清空缓存，使后续 ClientIntroduction 读取新关联 GO 的真实频率。
            clear_wifi_caches(&wifi_state, &mac_frequency);
            Ok(P2pAssociation {
                local_addr: local_addr.into(),
                interface: NetworkInterfaceId(interface),
                guard: Box::new(CacheInvalidatingJoinGuard {
                    inner: Some(guard),
                    wifi_state,
                    mac_frequency,
                }),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_interface_lease_is_exclusive_and_released() {
        let token = P2pSessionToken::acquire().unwrap();
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }

    #[test]
    fn background_scan_suppression_flag_toggles_cleanly() {
        let driver = WindowsWifiP2pDriver::default();
        assert!(!driver.is_background_scan_suppressed());
        driver.set_background_scan_suppressed(true);
        assert!(driver.is_background_scan_suppressed());
        driver.set_background_scan_suppressed(false);
        assert!(!driver.is_background_scan_suppressed());
    }
}
