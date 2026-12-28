//! macOS 原生 Wi-Fi Direct（P2P）驱动，通过 SDK 通用关联契约加入手机 GO 并恢复原网络。
//!
//! macOS 公开 `CoreWLAN` API 不支持独立并发虚拟接口，因此本驱动坚持保守不断网与局域网优先策略。

mod native;

use interconnect_core::driver_api::{wifi_p2p::*, StopToken};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const PROBE_CACHE_TTL: Duration = Duration::from_secs(60);

/// macOS 驱动实例持有能力快照、诊断、扫描抑制开关与关联记录；物理无线网卡租约在进程内互斥。
#[derive(Default)]
pub struct MacosWifiP2pDriver {
    diagnostics: P2pDiagnostics,
    background_scan_suppressed: AtomicBool,
    cached_concurrency: Mutex<Option<(Instant, WifiConcurrencyCapabilities)>>,
}

impl MacosWifiP2pDriver {
    /// 查询本机 `CoreWLAN` Wi-Fi Direct 驱动就绪状态（内部复用 60 秒探测缓存）。
    pub fn status(&self) -> P2pStatus {
        self.diagnostics.status(native::probe)
    }

    /// 返回最近一次加入 P2P 组的诊断记录。
    pub fn last_join(&self) -> Option<P2pJoinRecord> {
        self.diagnostics.last_join()
    }

    /// 返回 `(累计加入尝试次数, 累计失败次数)`。
    pub fn join_stats(&self) -> (u64, u64) {
        self.diagnostics.join_stats()
    }
}

impl WifiP2pDriver for MacosWifiP2pDriver {
    fn capabilities(&self) -> P2pCapabilities {
        match self.status() {
            P2pStatus::Ready { capabilities, .. } => capabilities,
            _ => P2pCapabilities::default(),
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        native::local_wifi_info()
    }

    fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
        native::live_wifi_association()
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        let mut cache = self
            .cached_concurrency
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some((at, caps)) = cache.as_ref() {
            if at.elapsed() < PROBE_CACHE_TTL {
                return caps.clone();
            }
        }
        let status = self.status();
        let iface = (!status.interface().is_empty()).then_some(status.interface());
        let caps = native::concurrency_capabilities(iface);
        *cache = Some((Instant::now(), caps.clone()));
        caps
    }

    fn switches_primary_wifi_for(&self, action: P2pAction) -> bool {
        match action {
            // macOS CoreWLAN 公开接口不支持无损并发虚拟 GO / GC，固定视为会切主网。
            P2pAction::HostAutonomousGo | P2pAction::JoinConcurrentGc => true,
            P2pAction::JoinLegacySwitchSta => self
                .local_wifi_info()
                .is_none_or(|info| info.state != WifiConnectionState::Disconnected),
        }
    }

    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        native::snapshot_primary_network()
    }

    fn set_background_scan_suppressed(&self, suppressed: bool) {
        self.background_scan_suppressed
            .store(suppressed, Ordering::Release);
        native::set_background_scan_suppressed(suppressed);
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

    fn join_group(&self, cfg: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
        self.join_group_staged(cfg, stop, &|| true, &|| true)
    }

    fn join_group_while(
        &self, cfg: &P2pJoinConfig, stop: StopToken, active: &dyn Fn() -> bool,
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
        anyhow::ensure!(active(), "入组许可已撤销");
        self.diagnostics.join_recorded(cfg, stop, |cfg, stop| {
            native::join(cfg, stop, active, will_associate)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoked_join_never_touches_the_network_or_records_an_attempt() {
        let driver = MacosWifiP2pDriver::default();
        assert!(driver.join_group_while(
            &P2pJoinConfig::default(), StopToken::default(), &|| false,
        ).is_err());
        assert_eq!(driver.join_stats(), (0, 0));
    }

    #[test]
    fn physical_interface_lease_is_exclusive_and_released() {
        let token = P2pSessionToken::acquire().unwrap();
        assert!(P2pSessionToken::acquire().is_err());
        drop(token);
        assert!(P2pSessionToken::acquire().is_ok());
    }

    #[test]
    fn driver_probe_and_local_wifi_info_do_not_panic() {
        let driver = MacosWifiP2pDriver::default();
        let _status = driver.status();
        let _info = driver.local_wifi_info();
        let _snap = driver.snapshot_primary_network();
        assert_eq!(driver.join_stats(), (0, 0));
        assert!(driver.last_join().is_none());
    }

    #[test]
    fn concurrency_capabilities_report_conservative_apple_profile() {
        let driver = MacosWifiP2pDriver::default();
        let caps = driver.concurrency_capabilities();
        assert_eq!(caps.vendor, WifiVendor::Apple);
        assert!(matches!(
            caps.bus_type,
            WifiBusType::Integrated | WifiBusType::Usb
        ));
        assert_eq!(caps.sta_go, CapabilityState::Unsupported);
        assert_eq!(caps.sta_gc, CapabilityState::Unsupported);
        assert!(!caps.adapter_fingerprint.is_empty());
        assert!(caps.os_version.as_deref().is_some_and(|v| v.starts_with("macOS")));
        assert!(driver.switches_primary_wifi_for(P2pAction::HostAutonomousGo));
        assert!(driver.switches_primary_wifi_for(P2pAction::JoinConcurrentGc));
        driver.invalidate_probe_cache();
    }

    #[test]
    fn background_scan_suppression_toggles_driver_and_native_state() {
        let driver = MacosWifiP2pDriver::default();
        assert!(!driver.is_background_scan_suppressed());
        driver.set_background_scan_suppressed(true);
        assert!(driver.is_background_scan_suppressed());
        assert!(native::is_background_scan_suppressed());
        driver.set_background_scan_suppressed(false);
        assert!(!driver.is_background_scan_suppressed());
        assert!(!native::is_background_scan_suppressed());
    }

    #[test]
    fn empty_ssid_and_cancelled_stop_token_fail_without_touching_wifi() {
        let driver = MacosWifiP2pDriver::default();

        let empty_err = driver
            .join_group(&P2pJoinConfig::default(), StopToken::default())
            .err()
            .expect("空 SSID 应返回错误");
        assert_eq!(
            empty_err
                .downcast_ref::<P2pJoinError>()
                .map(|err| err.result),
            Some(P2pJoinResult::ScanMiss)
        );
        assert_eq!(
            driver.last_join().map(|record| record.result),
            Some(P2pJoinResult::ScanMiss)
        );

        let stop = StopToken::default();
        stop.request_stop();
        let cfg = P2pJoinConfig {
            ssid: "DIRECT-fixture".into(),
            pwd: "fixture-passphrase".into(),
            ..Default::default()
        };
        let cancel_err = driver
            .join_group(&cfg, stop)
            .err()
            .expect("已取消代次应立即中止");
        assert!(cancel_err.downcast_ref::<P2pJoinError>().is_none());
        assert_eq!(driver.join_stats(), (2, 2));
        assert_eq!(
            driver.last_join().map(|record| record.result),
            Some(P2pJoinResult::Aborted)
        );
    }
}
