//! 互联协议入组配置与通用无线关联契约之间的适配。

use super::ProtectionVerdict;
use crate::driver_api::{
    wifi_p2p::{
        P2pAction, P2pAssociation, P2pHostConfig, P2pHostedGroup, P2pJoinConfig, WifiP2pDriver,
    },
    StopToken,
};

impl super::P2pPolicy {
    /// 主动、被动升级的唯一入组入口。确认仅对当次请求有效，返回后重新验证取消与偏好。
    pub(crate) fn join_for_service(
        &self,
        service: &str,
        peer_on_lan: bool,
        cfg: &crate::wire::netbus_frame::WifiP2pConfig,
        stop: &StopToken,
        check: impl Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<P2pAssociation> {
        let action = self
            .preferred_client_join_action()
            .unwrap_or(P2pAction::JoinLegacySwitchSta);
        let allowed = || {
            self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
                && self.service_action_allowed(service, peer_on_lan, action)
        };
        let active = || stop.check().is_ok() && check().is_ok() && allowed();
        stop.check()?;
        anyhow::ensure!(allowed(), "当前策略禁止 Wi-Fi 直连，请连接同一局域网");
        anyhow::ensure!(
            self.authorize_action(service, action, &active),
            "未允许临时切换 Wi-Fi"
        );
        stop.check()?;
        check()?;
        anyhow::ensure!(allowed(), "Wi-Fi 直连许可已撤销");

        let mut protection = (action == P2pAction::JoinConcurrentGc)
            .then(|| self.begin_network_protection());
        let platform_cfg = platform_join_config(cfg);
        let mut joined = match action {
            P2pAction::JoinConcurrentGc => {
                stop.check()?;
                let assoc = self
                    .driver()
                    .join_concurrent_group(&platform_cfg, stop.clone(), &active)?;
                stop.check()?;
                anyhow::ensure!(active(), "并发入组期间已取消或撤销许可");
                assoc
            }
            P2pAction::JoinLegacySwitchSta | P2pAction::HostAutonomousGo => {
                connect_to_phone_p2p_group(self.driver(), cfg, stop.clone(), &active)?
            }
        };

        if let Some(guard) = protection.as_mut() {
            if let ProtectionVerdict::AbortAndRecover {
                anomaly,
                mark_unstable,
                ..
            } = self.poll_network_protection(guard)
            {
                drop(joined);
                if mark_unstable {
                    self.record_concurrent_session_unstable(action, anomaly);
                }
                anyhow::bail!("并发 P2P GC 入组触发主网络异常（{}），已自动止损释放", anomaly.as_str());
            }
        }

        joined.guard = self.track_association(joined.guard);
        Ok(joined)
    }

    /// 在本机独立虚拟网卡上建立 Autonomous GO 组的唯一策略入口。
    /// 校验动作级策略与宿主准入后调用平台建组，并结合 `NetworkProtectionGuard` 复核主网。
    pub(crate) fn host_for_service(
        &self,
        service: &str,
        peer_on_lan: bool,
        config: &P2pHostConfig,
        stop: &StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        let action = P2pAction::HostAutonomousGo;
        let allowed = || {
            self.allow_host_autonomous_go(service, peer_on_lan)
                && self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
        };
        let active = || stop.check().is_ok() && allowed();
        stop.check()?;
        anyhow::ensure!(allowed(), "当前策略或平台不支持本地 Autonomous GO 建组");
        anyhow::ensure!(
            self.authorize_action(service, action, &active),
            "未允许建立 Wi-Fi Direct 组"
        );
        stop.check()?;
        anyhow::ensure!(allowed(), "Wi-Fi Direct 建组许可已撤销");

        let mut protection = self.begin_network_protection();
        let mut hosted = self.driver().host_group(config, stop.clone())?;
        stop.check()?;
        anyhow::ensure!(allowed(), "Wi-Fi Direct 建组期间已取消或撤销许可");

        if let ProtectionVerdict::AbortAndRecover {
            anomaly,
            mark_unstable,
            ..
        } = self.poll_network_protection(&mut protection)
        {
            drop(hosted);
            if mark_unstable {
                self.record_concurrent_session_unstable(action, anomaly);
            }
            anyhow::bail!("本地虚拟 GO 建组触发主网络异常（{}），已自动止损释放", anomaly.as_str());
        }

        hosted.guard = self.track_association(hosted.guard);
        Ok(hosted)
    }
}

/// 将互联协议中的入组配置转换为平台网络参数，不把 KCP 或逻辑路由句柄传入平台。
fn connect_to_phone_p2p_group(
    driver: &dyn WifiP2pDriver,
    cfg: &crate::wire::netbus_frame::WifiP2pConfig,
    stop: StopToken,
    active: &dyn Fn() -> bool,
) -> anyhow::Result<P2pAssociation> {
    stop.check()?;
    let joined = driver.join_group_while(&platform_join_config(cfg), stop.clone(), active)?;
    stop.check()?;
    anyhow::ensure!(active(), "入组期间已取消或撤销许可");
    Ok(joined)
}

fn platform_join_config(cfg: &crate::wire::netbus_frame::WifiP2pConfig) -> P2pJoinConfig {
    P2pJoinConfig {
        ssid: cfg.ssid.clone(),
        pwd: cfg.pwd.clone(),
        auth_type: cfg.auth_type,
        band_type: cfg.band_type,
        channel: cfg.channel,
        local_ip: cfg.local_ip.clone(),
        mac_addr: cfg.mac_addr.clone(),
        peer_ipv4: cfg
            .kcp_server
            .as_ref()
            .and_then(|server| server.ip_addr.trim().parse().ok()),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::driver_api::wifi_p2p::{
        NetworkInterfaceId, P2pCapabilities, P2pJoinGuard, WifiInterfaceInfo,
    };
    use crate::wire::netbus_frame::{KcpConfig, WifiP2pConfig};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    pub(crate) struct FakeDriver {
        pub(crate) joins: AtomicUsize,
        pub(crate) restored: Arc<AtomicBool>,
        pub(crate) stop_after_join: bool,
    }

    struct FakeGuard(Arc<AtomicBool>);
    impl P2pJoinGuard for FakeGuard {}
    impl Drop for FakeGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    impl WifiP2pDriver for FakeDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: false,
                host_autonomous_go: false,
            }
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            None
        }
        fn join_group(&self, _: &P2pJoinConfig, stop: StopToken) -> anyhow::Result<P2pAssociation> {
            self.joins.fetch_add(1, Ordering::Release);
            if self.stop_after_join {
                stop.request_stop();
            }
            Ok(P2pAssociation {
                local_addr: "192.0.2.2".parse().unwrap(),
                interface: NetworkInterfaceId("fixture-iface".into()),
                guard: Box::new(FakeGuard(self.restored.clone())),
            })
        }
    }

    #[test]
    fn stop_between_association_and_kcp_drops_guard_before_returning() {
        let restored = Arc::new(AtomicBool::new(false));
        let driver = FakeDriver {
            joins: AtomicUsize::new(0),
            restored: restored.clone(),
            stop_after_join: true,
        };
        assert!(connect_to_phone_p2p_group(
            &driver,
            &WifiP2pConfig::default(),
            StopToken::default(),
            &|| true,
        )
        .is_err());
        assert!(restored.load(Ordering::Acquire));
    }

    #[test]
    fn successful_association_preserves_interface_and_guard_lifetime() {
        let restored = Arc::new(AtomicBool::new(false));
        let driver = FakeDriver {
            joins: AtomicUsize::new(0),
            restored: restored.clone(),
            stop_after_join: false,
        };
        let association =
            connect_to_phone_p2p_group(&driver, &WifiP2pConfig::default(), StopToken::default(), &|| true)
                .unwrap();
        assert_eq!(association.local_addr.to_string(), "192.0.2.2");
        assert_eq!(association.interface.0, "fixture-iface");
        assert!(!restored.load(Ordering::Acquire));
        drop(association);
        assert!(restored.load(Ordering::Acquire));
    }

    #[derive(Default)]
    struct SwitchHost {
        allowed: AtomicBool,
        confirmed: AtomicBool,
        revoke_on_confirmation: AtomicBool,
        prompts: AtomicUsize,
    }

    impl crate::host_api::HostAdapter for SwitchHost {
        fn snapshot(&self) -> crate::host_api::HostSnapshot {
            unreachable!()
        }
        fn hardware_descriptor(&self) -> crate::domain::hardware::HardwareDescriptor {
            unreachable!()
        }
        fn local_interfaces(&self) -> Vec<crate::host_api::LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(&self) -> crate::host_api::LocalNetworkIdentity {
            Default::default()
        }
        fn allow_p2p_upgrade(&self, service: &str, peer_on_lan: bool) -> bool {
            service == "fixture" && !peer_on_lan && self.allowed.load(Ordering::Acquire)
        }
        fn authorize_p2p_join(&self, _: &str, active: &dyn Fn() -> bool) -> bool {
            self.prompts.fetch_add(1, Ordering::Release);
            if !active() {
                return false;
            }
            if self.revoke_on_confirmation.load(Ordering::Acquire) {
                self.allowed.store(false, Ordering::Release);
            }
            self.confirmed.load(Ordering::Acquire)
        }
    }

    #[test]
    fn host_veto_and_revocation_prevent_even_forced_driver_calls() {
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        let driver = Arc::new(FakeDriver {
            joins: AtomicUsize::new(0),
            restored: Default::default(),
            stop_after_join: false,
        });
        let host = Arc::new(SwitchHost::default());
        let policy = P2pPolicy::new(driver.clone(), P2pPreference::Always).with_host(host.clone());
        let stop = StopToken::default();
        let cfg = WifiP2pConfig::default();
        let join = |lan| policy.join_for_service("fixture", lan, &cfg, &stop, || Ok(()));
        assert!(join(false).is_err());
        host.allowed.store(true, Ordering::Release);
        assert!(join(true).is_err());
        assert_eq!(host.prompts.load(Ordering::Acquire), 0);
        assert!(join(false).is_err());
        host.confirmed.store(true, Ordering::Release);
        host.revoke_on_confirmation.store(true, Ordering::Release);
        assert!(join(false).is_err());
        assert_eq!(host.prompts.load(Ordering::Acquire), 2);
        host.revoke_on_confirmation.store(false, Ordering::Release);
        host.allowed.store(true, Ordering::Release);
        let checks = AtomicUsize::new(0);
        assert!(policy.join_for_service("fixture", false, &cfg, &stop, || {
            anyhow::ensure!(checks.fetch_add(1, Ordering::Relaxed) == 0, "任务已取消");
            Ok(())
        }).is_err());
        assert_eq!(driver.joins.load(Ordering::Acquire), 0);
        let joined = join(false).unwrap();
        assert!(!driver.restored.load(Ordering::Acquire));
        drop(joined);
        assert!(driver.restored.load(Ordering::Acquire));
        stop.request_stop();
        assert!(join(false).is_err());
        assert_eq!(driver.joins.load(Ordering::Acquire), 1);
    }

    #[test]
    fn protocol_join_config_only_exposes_network_association_parameters() {
        let cfg = WifiP2pConfig {
            ssid: "DIRECT-EXAMPLE".into(),
            pwd: String::from("example-only"),
            auth_type: 2,
            band_type: 5,
            channel: 36,
            local_ip: "192.0.2.2".into(),
            mac_addr: "02:00:00:00:00:01".into(),
            kcp_server: Some(KcpConfig {
                ip_addr: "192.0.2.1".into(),
                port: 12345,
            }),
            ..Default::default()
        };
        let joined = platform_join_config(&cfg);
        assert_eq!(joined.ssid, cfg.ssid);
        assert_eq!(joined.pwd, cfg.pwd);
        assert_eq!(joined.auth_type, cfg.auth_type);
        assert_eq!(joined.band_type, cfg.band_type);
        assert_eq!(joined.channel, cfg.channel);
        assert_eq!(joined.mac_addr, cfg.mac_addr);
        assert_eq!(joined.local_ip, cfg.local_ip);
        assert_eq!(joined.peer_ipv4, Some("192.0.2.1".parse().unwrap()));
        let invalid = WifiP2pConfig {
            kcp_server: Some(KcpConfig {
                ip_addr: "not-an-ip".into(),
                port: 12345,
            }),
            ..cfg
        };
        assert_eq!(platform_join_config(&invalid).peer_ipv4, None);
    }

    #[test]
    fn host_for_service_aborts_drops_guard_and_marks_unstable_on_primary_disconnect() {
        use crate::driver_api::wifi_p2p::{
            CapabilityState, ConnectivityState, PrimaryNetworkSnapshot, RouteInfo,
            WifiConcurrencyCapabilities,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};

        struct HijackingHostDriver {
            hosted_dropped: Arc<AtomicBool>,
            after_host: AtomicBool,
        }

        impl WifiP2pDriver for HijackingHostDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: true,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    adapter_fingerprint: "fixture-hijack-adapter".into(),
                    sta_go: CapabilityState::Advertised,
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                None
            }
            fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
                let broken = self.after_host.load(Ordering::Acquire);
                Some(PrimaryNetworkSnapshot {
                    connected: !broken,
                    interface: NetworkInterfaceId("wlan0".into()),
                    network_fingerprint: [0x55; 32],
                    local_addresses: vec!["192.0.2.20".parse().unwrap()],
                    default_route: Some(RouteInfo {
                        interface: NetworkInterfaceId("wlan0".into()),
                        gateway: Some("192.0.2.1".parse().unwrap()),
                        metric: 20,
                    }),
                    frequency_mhz: Some(5745),
                    connectivity: if broken {
                        ConnectivityState::Disconnected
                    } else {
                        ConnectivityState::Online
                    },
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn host_group(
                &self,
                _: &P2pHostConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pHostedGroup> {
                self.after_host.store(true, Ordering::Release);
                Ok(P2pHostedGroup {
                    ssid: "DIRECT-fixture".into(),
                    passphrase: "fixture-pass".into(),
                    local_addr: "192.0.2.1".parse().unwrap(),
                    interface: NetworkInterfaceId("p2p0".into()),
                    channel_or_freq: 0,
                    mac_addr: "02:00:00:00:00:02".into(),
                    guard: Box::new(FakeGuard(self.hosted_dropped.clone())),
                })
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let driver = Arc::new(HijackingHostDriver {
            hosted_dropped: dropped.clone(),
            after_host: AtomicBool::new(false),
        });
        let policy = P2pPolicy::new(driver, P2pPreference::Auto);
        let res = policy.host_for_service(
            "pcmanager:miLyraShareTransfer",
            true,
            &P2pHostConfig::default(),
            &StopToken::default(),
        );
        assert!(res.is_err());
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(policy.primary_interruption_count(), 1);
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_go,
            CapabilityState::Unstable
        );
    }
}
