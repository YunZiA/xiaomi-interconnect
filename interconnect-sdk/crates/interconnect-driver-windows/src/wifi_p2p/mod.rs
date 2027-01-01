//! 原生 Wi-Fi P2P 驱动，通过 SDK 通用关联契约工作。

mod cache;
mod interfaces;
mod native;
mod pnp;
mod snapshot;
mod virtual_go;

use self::interfaces::WifiInterfaces;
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
    interfaces: Arc<WifiInterfaces>,
    concurrency_cache: Mutex<Option<(Instant, String, WifiConcurrencyCapabilities)>>,
    background_scan_suppressed: Arc<AtomicBool>,
}

/// 在释放原生 P2P 入组守卫并触发原网络恢复后清空网卡状态与频率缓存。
struct CacheInvalidatingJoinGuard {
    inner: Option<native::P2pWlanGuard>,
    interfaces: Arc<WifiInterfaces>,
}

impl P2pJoinGuard for CacheInvalidatingJoinGuard {
    fn associated_wifi_info(&self, include_frequency: bool) -> Option<WifiInterfaceInfo> {
        self.inner.as_ref()?.associated_wifi_info(include_frequency)
    }
}

impl Drop for CacheInvalidatingJoinGuard {
    fn drop(&mut self) {
        drop(self.inner.take());
        self.interfaces.clear();
        crate::network::invalidate_ssid_cache();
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
        let candidate = self.interfaces.current_candidate();
        if status_needs_refresh(&status, candidate.as_ref()) {
            self.diagnostics.invalidate_cache();
            status = self.diagnostics.status(native::probe);
        }
        if let P2pStatus::Ready { capabilities, .. } = &mut status {
            if self.disable_virtual_go {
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
    /// 查询本机 `Windows.Devices.WiFiDirect` Autonomous GO 广播器是否可用（仅用于诊断展示）。
    pub fn winrt_p2p_available(&self) -> bool {
        matches!(
            self.status(),
            P2pStatus::Ready { capabilities, .. } if capabilities.host_autonomous_go
        )
    }

    fn hardware_capabilities(&self, status: &P2pStatus) -> WifiConcurrencyCapabilities {
        if let Ok(guard) = self.concurrency_cache.lock() {
            if let Some((at, guid, caps)) = guard.as_ref() {
                if guid == status.interface_guid() && at.elapsed() < CONCURRENCY_CACHE_TTL {
                    return caps.clone();
                }
            }
        }
        // WinRT 广播器可用仅映射为 Advertised，绝不在此直接置为 Verified。
        let winrt_go_available = matches!(
            status,
            P2pStatus::Ready { capabilities, .. } if capabilities.host_autonomous_go
        );
        let caps = pnp::probe_concurrency_capabilities(
            status.interface(),
            status.interface_guid(),
            winrt_go_available,
        );
        if let Ok(mut guard) = self.concurrency_cache.lock() {
            *guard = Some((
                Instant::now(),
                status.interface_guid().to_owned(),
                caps.clone(),
            ));
        }
        caps
    }
}

fn status_needs_refresh(status: &P2pStatus, candidate: Option<&native::WlanInterface>) -> bool {
    match status {
        P2pStatus::Ready { interface_guid, .. } => candidate
            .is_none_or(|candidate| native::guid_to_string(&candidate.guid) != *interface_guid),
        P2pStatus::Unsupported { .. } | P2pStatus::Failed { .. } => candidate.is_some(),
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use windows::core::GUID;

    fn candidate(id: u128) -> native::WlanInterface {
        native::WlanInterface {
            guid: GUID::from_u128(id),
            description: "示例无线网卡".into(),
            connected: false,
            ready: true,
        }
    }

    #[test]
    fn cached_ready_status_is_invalid_after_candidate_disappears() {
        let candidate = candidate(1);
        let status = P2pStatus::Ready {
            backend: P2pBackend::WlanApi,
            interface: "示例无线网卡".into(),
            interface_guid: native::guid_to_string(&candidate.guid),
            capabilities: P2pCapabilities::default(),
        };
        assert!(status_needs_refresh(&status, None));
    }

    #[test]
    fn cached_status_is_invalid_when_candidate_guid_changes() {
        let first = candidate(1);
        let second = candidate(2);
        let status = P2pStatus::Ready {
            backend: P2pBackend::WlanApi,
            interface: "示例无线网卡".into(),
            interface_guid: native::guid_to_string(&first.guid),
            capabilities: P2pCapabilities::default(),
        };
        assert!(status_needs_refresh(&status, Some(&second)));
        assert!(!status_needs_refresh(&status, Some(&first)));
    }

    #[test]
    fn unsupported_status_is_refreshed_when_a_candidate_appears() {
        let status = P2pStatus::Unsupported {
            reason: "示例".into(),
        };
        assert!(status_needs_refresh(&status, Some(&candidate(1))));
        assert!(!status_needs_refresh(&status, None));
    }
}

impl WifiP2pDriver for WindowsWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        }
    }

    fn supports_role_pair_type(&self, role_pair_type: i32) -> bool {
        let capabilities = self.capabilities();
        matches!(role_pair_type, ROLE_PAIR_GC_GO | ROLE_PAIR_STA_SOFT_AP)
            && capabilities.join_legacy_ap
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        let status = self.status();
        let mut caps = self.hardware_capabilities(&status);
        // 仅凭物理层类型可能漏报 6 GHz。实测频段不写回寿命更长的硬件缓存。
        if let Some(band) = self
            .interfaces
            .frequency_on(status.interface_guid())
            .and_then(WifiBand::from_frequency_mhz)
        {
            if !caps.bands.contains(&band) {
                caps.bands.push(band);
            }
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
        self.interfaces.clear();
        if let Ok(mut guard) = self.concurrency_cache.lock() {
            *guard = None;
        }
    }

    fn host_group(
        &self,
        config: &P2pHostConfig,
        stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        self.host_group_with_baseline(config, stop, None)
            .map(|(hosted, _)| hosted)
    }

    fn host_group_with_baseline(
        &self,
        config: &P2pHostConfig,
        stop: StopToken,
        baseline: Option<&PrimaryNetworkSnapshot>,
    ) -> anyhow::Result<(P2pHostedGroup, Option<PrimaryNetworkSnapshot>)> {
        anyhow::ensure!(!self.disable_virtual_go, "已停用 Windows 本地建组");
        virtual_go::host_autonomous_go(config, stop, baseline)
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(self.interfaces.active())
    }

    fn passive_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(self.interfaces.passive())
    }

    fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
        Some(self.interfaces.live_association())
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
        self.interfaces.clear();
        stop.check()?;
        anyhow::ensure!(active(), "Wi-Fi 入组许可已撤销");
        let interfaces = Arc::clone(&self.interfaces);
        let suppress_scan = self.is_background_scan_suppressed();
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            let (local_addr, interface, guard) = native::join_staged(
                cfg,
                stop,
                suppress_scan,
                Some(&interfaces),
                active,
                will_associate,
            )?;
            // 关联改变了网卡角色，后台观测需重新枚举；握手直接读取守卫中的接口。
            interfaces.clear();
            Ok(P2pAssociation {
                local_addr: local_addr.into(),
                interface: NetworkInterfaceId(interface),
                guard: Box::new(CacheInvalidatingJoinGuard {
                    inner: Some(guard),
                    interfaces,
                }),
            })
        })
    }
}
