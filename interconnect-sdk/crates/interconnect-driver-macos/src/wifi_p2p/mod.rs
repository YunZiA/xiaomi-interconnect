//! macOS 原生 Wi-Fi Direct（P2P）驱动，通过 SDK 通用关联契约加入手机 GO 并恢复原网络。

mod native;

use interconnect_core::driver_api::{wifi_p2p::*, StopToken};

/// macOS 驱动实例持有能力快照、诊断与关联记录；物理无线网卡租约在进程内互斥。
#[derive(Default)]
pub struct MacosWifiP2pDriver {
    diagnostics: P2pDiagnostics,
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

    fn join_group(&self, cfg: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
        self.join_group_while(cfg, stop, &|| true)
    }

    fn join_group_while(
        &self, cfg: &P2pJoinConfig, stop: StopToken, active: &dyn Fn() -> bool,
    ) -> anyhow::Result<P2pAssociation> {
        anyhow::ensure!(active(), "入组许可已撤销");
        self.diagnostics
            .join_recorded(cfg, stop, |cfg, stop| native::join(cfg, stop, active))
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
        assert_eq!(driver.join_stats(), (0, 0));
        assert!(driver.last_join().is_none());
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
