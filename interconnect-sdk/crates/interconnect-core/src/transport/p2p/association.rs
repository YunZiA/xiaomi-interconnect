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
        let target_ssid = cfg.ssid.trim();
        // 分阶段实时读取网卡关联状态（绕过驱动短期缓存），既防止授权/扫描期间用户刚连上其他 Wi-Fi 被打断，
        // 又在关联提交后区分「目标 P2P GO」与「其他 Wi-Fi」，避免连上手机 GO 后误触发自我撤销。
        let associating_target = std::sync::atomic::AtomicBool::new(false);
        let had_primary_wifi_before_associate = std::sync::atomic::AtomicBool::new(false);
        let authorized_wifi_switch = std::sync::atomic::AtomicBool::new(false);
        let enforce_switch_consent = std::sync::atomic::AtomicBool::new(false);

        let current_switches = || {
            if !associating_target.load(std::sync::atomic::Ordering::Acquire) {
                let switches = self.live_switches_primary_wifi_before_associate(action, target_ssid);
                had_primary_wifi_before_associate
                    .store(switches, std::sync::atomic::Ordering::Release);
                switches
            } else {
                self.live_switches_primary_wifi_after_associate(
                    action,
                    target_ssid,
                    had_primary_wifi_before_associate.load(std::sync::atomic::Ordering::Acquire),
                )
            }
        };
        let allowed = || {
            let switches = current_switches();
            if enforce_switch_consent.load(std::sync::atomic::Ordering::Acquire)
                && switches
                && !authorized_wifi_switch.load(std::sync::atomic::Ordering::Acquire)
            {
                return false;
            }
            self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
                && self.service_action_allowed_with_impact(service, peer_on_lan, action, switches)
        };
        let active = || stop.check().is_ok() && check().is_ok() && allowed();
        stop.check()?;
        anyhow::ensure!(allowed(), "当前策略禁止 Wi-Fi 直连，请连接同一局域网");
        let initial_switches = current_switches();
        anyhow::ensure!(
            self.authorize_action_with_impact(service, action, initial_switches, &active),
            "未允许临时切换 Wi-Fi"
        );
        if initial_switches {
            authorized_wifi_switch.store(true, std::sync::atomic::Ordering::Release);
        }
        stop.check()?;
        check()?;
        let post_auth_switches = current_switches();
        anyhow::ensure!(
            self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
                && self.service_action_allowed_with_impact(
                    service,
                    peer_on_lan,
                    action,
                    post_auth_switches,
                ),
            "Wi-Fi 直连许可已撤销"
        );
        if post_auth_switches
            && !authorized_wifi_switch.load(std::sync::atomic::Ordering::Acquire)
        {
            anyhow::ensure!(
                self.authorize_action_with_impact(service, action, true, &active),
                "未允许临时切换 Wi-Fi"
            );
            authorized_wifi_switch.store(true, std::sync::atomic::Ordering::Release);
        }
        enforce_switch_consent.store(true, std::sync::atomic::Ordering::Release);
        anyhow::ensure!(allowed(), "Wi-Fi 直连许可已撤销");

        let will_associate = || {
            if stop.check().is_err() || check().is_err() {
                return false;
            }
            let switches_now = self.live_switches_primary_wifi_before_associate(action, target_ssid);
            if switches_now && !authorized_wifi_switch.load(std::sync::atomic::Ordering::Acquire) {
                return false;
            }
            if !self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
                || !self.service_action_allowed_with_impact(
                    service,
                    peer_on_lan,
                    action,
                    switches_now,
                )
            {
                return false;
            }
            had_primary_wifi_before_associate
                .store(switches_now, std::sync::atomic::Ordering::Release);
            associating_target.store(true, std::sync::atomic::Ordering::Release);
            true
        };

        let mut protection = (action == P2pAction::JoinConcurrentGc)
            .then(|| self.begin_network_protection());
        if let Some(guard) = &protection {
            self.require_lan_baseline(guard)?;
        }
        let platform_cfg = platform_join_config(cfg);
        let mut joined = match action {
            P2pAction::JoinConcurrentGc => {
                stop.check()?;
                let assoc = match self
                    .driver()
                    .join_concurrent_group(&platform_cfg, stop.clone(), &active)
                {
                    Ok(assoc) => assoc,
                    Err(err) => {
                        self.record_driver_error_anomaly(action, &err, protection.as_mut());
                        return Err(err);
                    }
                };
                stop.check()?;
                anyhow::ensure!(active(), "并发入组期间已取消或撤销许可");
                assoc
            }
            P2pAction::JoinLegacySwitchSta | P2pAction::HostAutonomousGo => {
                connect_to_phone_p2p_group(
                    self.driver(),
                    cfg,
                    stop.clone(),
                    &active,
                    &will_associate,
                    &associating_target,
                )?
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

        joined.guard = self.track_association_for_action(action, joined.guard);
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
        let switches_primary_wifi = self.switches_primary_wifi_for(action);
        let allowed = || {
            self.allow_host_autonomous_go(service, peer_on_lan)
                && self.p2p_upgrade_allowed_for_service(true, peer_on_lan)
        };
        let active = || stop.check().is_ok() && allowed();
        stop.check()?;
        anyhow::ensure!(allowed(), "当前策略或平台不支持本地 Autonomous GO 建组");
        anyhow::ensure!(
            self.authorize_action_with_impact(service, action, switches_primary_wifi, &active),
            "未允许建立 Wi-Fi Direct 组"
        );
        stop.check()?;
        anyhow::ensure!(allowed(), "Wi-Fi Direct 建组许可已撤销");

        let mut protection = self.begin_network_protection();
        self.require_lan_baseline(&protection)?;
        let mut hosted = match self.driver().host_group(config, stop.clone()) {
            Ok(hosted) => hosted,
            Err(err) => {
                self.record_driver_error_anomaly(action, &err, Some(&mut protection));
                return Err(err);
            }
        };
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

        hosted.guard = self.track_association_for_action(action, hosted.guard);
        Ok(hosted)
    }
}

/// 将互联协议中的入组配置转换为平台网络参数，不把 KCP 或逻辑路由句柄传入平台。
fn connect_to_phone_p2p_group(
    driver: &dyn WifiP2pDriver,
    cfg: &crate::wire::netbus_frame::WifiP2pConfig,
    stop: StopToken,
    active: &dyn Fn() -> bool,
    will_associate: &dyn Fn() -> bool,
    associating_target: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<P2pAssociation> {
    stop.check()?;
    let joined =
        driver.join_group_staged(&platform_join_config(cfg), stop.clone(), active, will_associate)?;
    associating_target.store(true, std::sync::atomic::Ordering::Release);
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
        let associating = AtomicBool::new(false);
        assert!(connect_to_phone_p2p_group(
            &driver,
            &WifiP2pConfig::default(),
            StopToken::default(),
            &|| true,
            &|| true,
            &associating,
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
        let associating = AtomicBool::new(false);
        let association = connect_to_phone_p2p_group(
            &driver,
            &WifiP2pConfig::default(),
            StopToken::default(),
            &|| true,
            &|| true,
            &associating,
        )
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
        fn wifi_direct_mode(&self) -> crate::driver_api::wifi_p2p::WifiDirectMode {
            crate::driver_api::wifi_p2p::WifiDirectMode::AllowSwitch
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

    #[test]
    fn default_host_concurrent_only_blocks_legacy_switch_on_connected_wifi() {
        use crate::driver_api::wifi_p2p::WifiConnectionState;
        use crate::transport::p2p::{P2pPolicy, P2pPreference};

        struct DefaultConcurrentHost;
        impl crate::host_api::HostAdapter for DefaultConcurrentHost {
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
        }

        struct ConnectedLegacyDriver(AtomicUsize);
        impl WifiP2pDriver for ConnectedLegacyDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Connected,
                    ..Default::default()
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                self.0.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("should never be invoked")
            }
        }

        let driver = Arc::new(ConnectedLegacyDriver(AtomicUsize::new(0)));
        let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto)
            .with_host(Arc::new(DefaultConcurrentHost));
        assert!(!policy.allow_client_join_for_service("com.miui.mishare.connectivity:miShareBasic", false));
        assert!(policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &WifiP2pConfig::default(),
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert_eq!(driver.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn idle_wifi_join_succeeds_under_concurrent_only_even_after_adapter_becomes_connected() {
        use crate::driver_api::wifi_p2p::{WifiConnectionState, WifiDirectMode};
        use crate::transport::p2p::{P2pPolicy, P2pPreference};

        struct IdleToConnectedDriver {
            connected: AtomicBool,
            restored: Arc<AtomicBool>,
        }
        impl WifiP2pDriver for IdleToConnectedDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: if self.connected.load(Ordering::Acquire) {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    ..Default::default()
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                // 模拟空闲 Wi-Fi 网卡成功连上手机 GO，网卡状态即时变为 Connected。
                self.connected.store(true, Ordering::Release);
                Ok(P2pAssociation {
                    local_addr: "192.0.2.2".parse().unwrap(),
                    interface: NetworkInterfaceId("wlan0".into()),
                    guard: Box::new(FakeGuard(Arc::clone(&self.restored))),
                })
            }
        }

        struct ConcurrentDesktopLikeHost {
            mode: std::sync::Mutex<WifiDirectMode>,
        }
        impl crate::host_api::HostAdapter for ConcurrentDesktopLikeHost {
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
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                *self.mode.lock().unwrap()
            }
        }

        let restored = Arc::new(AtomicBool::new(false));
        let driver = Arc::new(IdleToConnectedDriver {
            connected: AtomicBool::new(false),
            restored: Arc::clone(&restored),
        });
        let host = Arc::new(ConcurrentDesktopLikeHost {
            mode: std::sync::Mutex::new(WifiDirectMode::ConcurrentOnly),
        });
        let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto).with_host(host);
        let assoc = policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &WifiP2pConfig::default(),
                &StopToken::default(),
                || Ok(()),
            )
            .expect("有线上网 + Wi-Fi 空闲入组成功后不应被误判切网并撤销");
        assert!(!restored.load(Ordering::Acquire));
        assert_eq!(
            policy.active_p2p_action(),
            Some(P2pAction::JoinLegacySwitchSta)
        );
        drop(assoc);
        assert!(restored.load(Ordering::Acquire));
        assert_eq!(policy.active_p2p_action(), None);
    }

    #[test]
    fn driver_structured_primary_error_triggers_circuit_breaker_on_err_path() {
        use crate::driver_api::wifi_p2p::{
            CapabilityState, NetworkAnomaly, P2pPrimaryNetworkError, WifiBusType,
            WifiConcurrencyCapabilities, WifiVendor,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};

        struct SelfCleaningFaultyDriver;
        impl WifiP2pDriver for SelfCleaningFaultyDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: true,
                }
            }
            fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
                WifiConcurrencyCapabilities {
                    vendor: WifiVendor::Realtek,
                    bus_type: WifiBusType::Pcie,
                    driver_version: Some("10.0.1.1".into()),
                    os_version: Some("Windows 11".into()),
                    adapter_fingerprint: "fixture-structured-err-fp".into(),
                    sta_go: CapabilityState::Advertised,
                    sta_gc: CapabilityState::Advertised,
                    ..Default::default()
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                None
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn join_concurrent_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
                _: &dyn Fn() -> bool,
            ) -> anyhow::Result<P2pAssociation> {
                Err(P2pPrimaryNetworkError::new(
                    NetworkAnomaly::PrimaryWifiDisconnected,
                    "驱动已自清理并返回主网断开",
                )
                .into())
            }
            fn host_group(
                &self,
                _: &P2pHostConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pHostedGroup> {
                Err(P2pPrimaryNetworkError::new(
                    NetworkAnomaly::DefaultRouteHijacked,
                    "驱动已自清理并返回默认路由抢占",
                )
                .into())
            }
        }

        let policy = P2pPolicy::new(Arc::new(SelfCleaningFaultyDriver), P2pPreference::Auto);
        assert!(policy
            .host_for_service(
                "pcmanager:miLyraShareTransfer",
                true,
                &P2pHostConfig::default(),
                &StopToken::default(),
            )
            .is_err());
        assert_eq!(policy.primary_interruption_count(), 1);
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_go,
            CapabilityState::Unstable
        );
        // GC 尚未受影响，再触发 GC 驱动结构化异常 -> GC 独立熔断。
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_gc,
            CapabilityState::Advertised
        );
        assert!(policy
            .join_for_service(
                "pcmanager:miLyraShareTransfer",
                true,
                &WifiP2pConfig::default(),
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert_eq!(policy.primary_interruption_count(), 2);
        assert_eq!(
            policy.effective_concurrency_capabilities().sta_gc,
            CapabilityState::Unstable
        );
    }

    #[test]
    fn idle_wifi_aborts_if_user_connects_to_other_wifi_during_authorization() {
        use crate::driver_api::wifi_p2p::{
            LiveWifiAssociation, WifiConnectionState, WifiDirectMode,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        use std::sync::Mutex;

        struct AuthRaceDriver {
            live_ssid: Mutex<Option<String>>,
            joins: AtomicUsize,
        }
        impl WifiP2pDriver for AuthRaceDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Disconnected,
                    ..Default::default()
                })
            }
            fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
                let ssid = self.live_ssid.lock().unwrap().clone();
                Some(LiveWifiAssociation {
                    state: if ssid.is_some() {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    connected_ssid: ssid,
                    interface: Some(NetworkInterfaceId("wlan0".into())),
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                self.joins.fetch_add(1, Ordering::Release);
                anyhow::bail!("不应触发切网入组")
            }
        }

        struct UserConnectsDuringAuthHost {
            driver: Arc<AuthRaceDriver>,
        }
        impl crate::host_api::HostAdapter for UserConnectsDuringAuthHost {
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
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
            fn authorize_p2p_action_with_impact(
                &self,
                _: &str,
                _: P2pAction,
                switches_primary_wifi: bool,
                active: &dyn Fn() -> bool,
            ) -> bool {
                assert!(!switches_primary_wifi);
                assert!(active());
                // 模拟用户在授权窗口内手动连接了家庭 Wi-Fi。
                *self.driver.live_ssid.lock().unwrap() = Some("fixture-home-wifi".into());
                true
            }
        }

        let driver = Arc::new(AuthRaceDriver {
            live_ssid: Mutex::new(None),
            joins: AtomicUsize::new(0),
        });
        let host = Arc::new(UserConnectsDuringAuthHost {
            driver: Arc::clone(&driver),
        });
        let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto).with_host(host);
        let cfg = WifiP2pConfig {
            ssid: "DIRECT-fixture-go".into(),
            ..Default::default()
        };
        assert!(policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &cfg,
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert_eq!(driver.joins.load(Ordering::Acquire), 0);
    }

    #[test]
    fn idle_wifi_aborts_if_user_connects_during_scan_even_when_cached_local_info_is_stale() {
        use crate::driver_api::wifi_p2p::{
            LiveWifiAssociation, WifiConnectionState, WifiDirectMode,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        use std::sync::Mutex;

        struct StaleCacheScanRaceDriver {
            live_ssid: Mutex<Option<String>>,
            connect_attempts: AtomicUsize,
        }
        impl WifiP2pDriver for StaleCacheScanRaceDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                // 模拟 Windows 5 秒状态缓存仍然返回陈旧的 Disconnected。
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Disconnected,
                    ..Default::default()
                })
            }
            fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
                let ssid = self.live_ssid.lock().unwrap().clone();
                Some(LiveWifiAssociation {
                    state: if ssid.is_some() {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    connected_ssid: ssid,
                    interface: Some(NetworkInterfaceId("wlan0".into())),
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn join_group_staged(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
                _: &dyn Fn() -> bool,
                will_associate: &dyn Fn() -> bool,
            ) -> anyhow::Result<P2pAssociation> {
                // 模拟扫描探测期间用户连上了家庭 Wi-Fi，此时提交关联前的 will_associate() 必须拒绝。
                *self.live_ssid.lock().unwrap() = Some("fixture-home-wifi".into());
                if !will_associate() {
                    anyhow::bail!("扫描期间用户已连上其他 Wi-Fi，放弃关联");
                }
                self.connect_attempts.fetch_add(1, Ordering::Release);
                anyhow::bail!("不应执行到实际关联")
            }
        }

        struct ConcurrentHost;
        impl crate::host_api::HostAdapter for ConcurrentHost {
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
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
        }

        let driver = Arc::new(StaleCacheScanRaceDriver {
            live_ssid: Mutex::new(None),
            connect_attempts: AtomicUsize::new(0),
        });
        let policy =
            P2pPolicy::new(driver.clone(), P2pPreference::Auto).with_host(Arc::new(ConcurrentHost));
        let cfg = WifiP2pConfig {
            ssid: "DIRECT-fixture-go".into(),
            ..Default::default()
        };
        assert!(policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &cfg,
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert_eq!(driver.connect_attempts.load(Ordering::Acquire), 0);
    }

    #[test]
    fn idle_wifi_distinguishes_target_p2p_ssid_from_user_newly_connected_ssid_after_associate() {
        use crate::driver_api::wifi_p2p::{
            LiveWifiAssociation, WifiConnectionState, WifiDirectMode,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        use std::sync::Mutex;

        struct StagedSsidDriver {
            live_ssid: Mutex<Option<String>>,
            result_ssid: String,
            restored: Arc<AtomicBool>,
        }
        impl WifiP2pDriver for StagedSsidDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                let ssid = self.live_ssid.lock().unwrap().clone();
                Some(WifiInterfaceInfo {
                    state: if ssid.is_some() {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    ..Default::default()
                })
            }
            fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
                let ssid = self.live_ssid.lock().unwrap().clone();
                Some(LiveWifiAssociation {
                    state: if ssid.is_some() {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    connected_ssid: ssid,
                    interface: Some(NetworkInterfaceId("wlan0".into())),
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn join_group_staged(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
                _: &dyn Fn() -> bool,
                will_associate: &dyn Fn() -> bool,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::ensure!(will_associate(), "关联前校验未通过");
                *self.live_ssid.lock().unwrap() = Some(self.result_ssid.clone());
                Ok(P2pAssociation {
                    local_addr: "192.0.2.2".parse().unwrap(),
                    interface: NetworkInterfaceId("wlan0".into()),
                    guard: Box::new(FakeGuard(Arc::clone(&self.restored))),
                })
            }
        }

        struct ConcurrentHost;
        impl crate::host_api::HostAdapter for ConcurrentHost {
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
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
        }

        let cfg = WifiP2pConfig {
            ssid: "DIRECT-fixture-go".into(),
            ..Default::default()
        };

        // 子场景 A：关联后网卡连上了本次目标 P2P GO（DIRECT-fixture-go），不应自我撤销。
        let restored_ok = Arc::new(AtomicBool::new(false));
        let ok_driver = Arc::new(StagedSsidDriver {
            live_ssid: Mutex::new(None),
            result_ssid: "DIRECT-fixture-go".into(),
            restored: Arc::clone(&restored_ok),
        });
        let ok_policy =
            P2pPolicy::new(ok_driver, P2pPreference::Auto).with_host(Arc::new(ConcurrentHost));
        let assoc = ok_policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &cfg,
                &StopToken::default(),
                || Ok(()),
            )
            .expect("关联到目标 P2P GO 时应保持成功");
        assert!(!restored_ok.load(Ordering::Acquire));
        drop(assoc);
        assert!(restored_ok.load(Ordering::Acquire));

        // 子场景 B：关联期间用户切到了其他 Wi-Fi（fixture-office-wifi != DIRECT-fixture-go），必须中止并释放守卫。
        let restored_mismatch = Arc::new(AtomicBool::new(false));
        let mismatch_driver = Arc::new(StagedSsidDriver {
            live_ssid: Mutex::new(None),
            result_ssid: "fixture-office-wifi".into(),
            restored: Arc::clone(&restored_mismatch),
        });
        let mismatch_policy = P2pPolicy::new(mismatch_driver, P2pPreference::Auto)
            .with_host(Arc::new(ConcurrentHost));
        assert!(mismatch_policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &cfg,
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert!(restored_mismatch.load(Ordering::Acquire));
    }

    #[test]
    fn idle_wifi_aborts_when_user_connects_between_profile_write_and_final_switch() {
        use crate::driver_api::wifi_p2p::{
            LiveWifiAssociation, WifiConnectionState, WifiDirectMode,
        };
        use crate::transport::p2p::{P2pPolicy, P2pPreference};
        use std::sync::Mutex;

        struct ThreeStepDriver {
            live_ssid: Mutex<Option<String>>,
            profile_written: AtomicBool,
            profile_cleaned_up: AtomicBool,
            radio_switches: AtomicUsize,
        }
        impl WifiP2pDriver for ThreeStepDriver {
            fn capabilities(&self) -> P2pCapabilities {
                P2pCapabilities {
                    join_legacy_ap: true,
                    discover_group: false,
                    host_autonomous_go: false,
                }
            }
            fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
                Some(WifiInterfaceInfo {
                    state: WifiConnectionState::Disconnected,
                    ..Default::default()
                })
            }
            fn live_wifi_association(&self) -> Option<LiveWifiAssociation> {
                let ssid = self.live_ssid.lock().unwrap().clone();
                Some(LiveWifiAssociation {
                    state: if ssid.is_some() {
                        WifiConnectionState::Connected
                    } else {
                        WifiConnectionState::Disconnected
                    },
                    connected_ssid: ssid,
                    interface: Some(NetworkInterfaceId("wlan0".into())),
                })
            }
            fn join_group(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
            ) -> anyhow::Result<P2pAssociation> {
                anyhow::bail!("unused")
            }
            fn join_group_staged(
                &self,
                _: &P2pJoinConfig,
                _: StopToken,
                active: &dyn Fn() -> bool,
                will_associate: &dyn Fn() -> bool,
            ) -> anyhow::Result<P2pAssociation> {
                // 步骤 1：写临时 profile 前检查许可（此时 Wi-Fi 空闲）。
                anyhow::ensure!(active(), "写配置前许可已撤销");
                // 步骤 2：写入临时 profile（对应 nmcli connection add / WlanSetProfile），
                // 期间用户连上了自己的 Wi-Fi。
                self.profile_written.store(true, Ordering::Release);
                *self.live_ssid.lock().unwrap() = Some("fixture-home-wifi".into());
                // 步骤 3：真正执行 connection up / WlanConnect 前再次复核 will_associate()。
                if !will_associate() {
                    self.profile_cleaned_up.store(true, Ordering::Release);
                    anyhow::bail!("切网前复核发现用户已连接新 Wi-Fi，已中止并清理临时配置");
                }
                self.radio_switches.fetch_add(1, Ordering::Release);
                anyhow::bail!("不应执行到实际切网")
            }
        }

        struct ConcurrentHost;
        impl crate::host_api::HostAdapter for ConcurrentHost {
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
            fn wifi_direct_mode(&self) -> WifiDirectMode {
                WifiDirectMode::ConcurrentOnly
            }
        }

        let driver = Arc::new(ThreeStepDriver {
            live_ssid: Mutex::new(None),
            profile_written: AtomicBool::new(false),
            profile_cleaned_up: AtomicBool::new(false),
            radio_switches: AtomicUsize::new(0),
        });
        let policy =
            P2pPolicy::new(driver.clone(), P2pPreference::Auto).with_host(Arc::new(ConcurrentHost));
        let cfg = WifiP2pConfig {
            ssid: "DIRECT-fixture-go".into(),
            ..Default::default()
        };
        assert!(policy
            .join_for_service(
                "com.miui.mishare.connectivity:miShareBasic",
                false,
                &cfg,
                &StopToken::default(),
                || Ok(()),
            )
            .is_err());
        assert!(driver.profile_written.load(Ordering::Acquire));
        assert!(driver.profile_cleaned_up.load(Ordering::Acquire));
        assert_eq!(driver.radio_switches.load(Ordering::Acquire), 0);
    }
}
