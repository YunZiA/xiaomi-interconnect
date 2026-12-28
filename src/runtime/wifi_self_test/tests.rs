use super::stage2_live_go::run_stage2_controlled_probe_with_binder;
use super::*;
use crate::platform::firewall::FirewallProfileSnapshot;
use interconnect_core::driver_api::wifi_p2p::{
    CapabilityState, ConnectivityState, NetworkInterfaceId, P2pAction, P2pAssociation,
    P2pCapabilities, P2pHostConfig, P2pHostedGroup, P2pJoinConfig, P2pJoinGuard,
    PrimaryNetworkSnapshot, RouteInfo, WifiBusType, WifiConcurrencyCapabilities,
    WifiConnectionState, WifiDirectMode, WifiInterfaceInfo, WifiP2pDriver, WifiVendor,
};
use interconnect_core::sdk::{host_adapter::HostAdapter, P2pPolicy, P2pPreference};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, Ordering};

struct DummyGuard(Arc<AtomicBool>);
impl P2pJoinGuard for DummyGuard {}
impl Drop for DummyGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct MockStage2Driver {
    host_ok: bool,
    drop_primary_after_host: bool,
    hosted_once: AtomicBool,
    guard_dropped: Arc<AtomicBool>,
}

impl WifiP2pDriver for MockStage2Driver {
    fn capabilities(&self) -> P2pCapabilities {
        P2pCapabilities {
            join_legacy_ap: true,
            discover_group: true,
            host_autonomous_go: true,
        }
    }

    fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
        WifiConcurrencyCapabilities {
            vendor: WifiVendor::Intel,
            bus_type: WifiBusType::Pcie,
            driver_version: Some("23.50.0.1".into()),
            os_version: Some("Windows 11".into()),
            adapter_fingerprint: "fixture-selftest-fp".into(),
            sta_go: CapabilityState::Advertised,
            sta_gc: CapabilityState::Unsupported,
            same_channel: CapabilityState::Advertised,
            ..Default::default()
        }
    }

    fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
        Some(WifiInterfaceInfo {
            state: WifiConnectionState::Connected,
            frequency_mhz: 5745,
            ..Default::default()
        })
    }

    fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
        let disrupted =
            self.drop_primary_after_host && self.hosted_once.load(Ordering::Acquire);
        Some(PrimaryNetworkSnapshot {
            connected: !disrupted,
            interface: NetworkInterfaceId("wlan0".into()),
            network_fingerprint: [0x33; 32],
            local_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
            default_route: if disrupted {
                None
            } else {
                Some(RouteInfo {
                    interface: NetworkInterfaceId("wlan0".into()),
                    gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                    metric: 20,
                })
            },
            frequency_mhz: Some(5745),
            connectivity: if disrupted {
                ConnectivityState::Disconnected
            } else {
                ConnectivityState::Online
            },
        })
    }

    fn join_group(
        &self,
        _config: &P2pJoinConfig,
        _stop: StopToken,
    ) -> anyhow::Result<P2pAssociation> {
        anyhow::bail!("unused")
    }

    fn host_group(
        &self,
        _config: &P2pHostConfig,
        stop: StopToken,
    ) -> anyhow::Result<P2pHostedGroup> {
        stop.check()?;
        if !self.host_ok {
            anyhow::bail!("模拟虚拟 GO 建组失败");
        }
        self.hosted_once.store(true, Ordering::Release);
        Ok(P2pHostedGroup {
            ssid: "DIRECT-fixture".into(),
            passphrase: "fixture-pass".into(),
            local_addr: Ipv4Addr::new(192, 168, 137, 1),
            interface: NetworkInterfaceId("p2p-virt0".into()),
            channel_or_freq: 5745,
            mac_addr: String::new(),
            guard: Box::new(DummyGuard(Arc::clone(&self.guard_dropped))),
        })
    }
}

#[test]
fn stage2_without_authenticated_phone_caps_at_local_go_verified_and_cleans_up() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: false,
        hosted_once: AtomicBool::new(false),
        guard_dropped: Arc::clone(&guard_dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let fw = FirewallProfileSnapshot::default();
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &fw,
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Completed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::LocalGoVerified.as_str()
    );
    assert_eq!(report.primary_interruptions, 0);
    assert_eq!(report.steps.len(), 10);
    assert!(
        guard_dropped.load(Ordering::Acquire),
        "临时虚拟接口守卫必须释放"
    );
    // 无手机闭环绝不晋升 Verified，保持 Advertised。
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Advertised
    );
}

#[test]
fn stage2_with_authenticated_phone_promotes_to_verified() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: false,
        hosted_once: AtomicBool::new(false),
        guard_dropped: Arc::clone(&guard_dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let fw = FirewallProfileSnapshot::default();
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &fw,
        Some(true),
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Completed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Verified.as_str()
    );
    assert_eq!(report.primary_interruptions, 0);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Verified
    );
}

#[test]
fn stage2_primary_disconnect_marks_adapter_unstable_and_counts_interruption() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: true,
        hosted_once: AtomicBool::new(false),
        guard_dropped: Arc::clone(&guard_dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let fw = FirewallProfileSnapshot::default();
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &fw,
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Failed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Unstable.as_str()
    );
    assert!(report.primary_interruptions >= 1);
    assert!(guard_dropped.load(Ordering::Acquire));
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Unstable
    );
}

#[test]
fn stage2_preserves_existing_verified_grade_and_skips_phone_probe_without_warning() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: false,
        hosted_once: AtomicBool::new(false),
        guard_dropped: Arc::clone(&guard_dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    policy.record_concurrent_session_verified(P2pAction::HostAutonomousGo);
    let fw = FirewallProfileSnapshot::default();
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &fw,
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Completed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Verified.as_str()
    );
    assert_eq!(report.steps[7].status, SelfTestStepStatus::Skipped);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Verified
    );
}

#[test]
fn stage2_honors_cancellation_token_immediately() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: false,
        hosted_once: AtomicBool::new(false),
        guard_dropped,
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let fw = FirewallProfileSnapshot::default();
    let stop = StopToken::default();
    stop.request_stop();
    let report = run_stage2_controlled_probe(driver.as_ref(), &policy, &fw, None, &stop);
    assert_eq!(report.phase, WifiSelfTestPhase::Cancelled);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Cancelled.as_str()
    );
}

#[test]
fn stage2_real_udp_bind_fails_without_localhost_fallback_on_unassigned_virtual_ip() {
    let guard_dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(MockStage2Driver {
        host_ok: true,
        drop_primary_after_host: false,
        hosted_once: AtomicBool::new(false),
        guard_dropped: Arc::clone(&guard_dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let fw = FirewallProfileSnapshot::default();
    // 真实 UdpSocket::bind 绑定未挂载在本机的 192.168.137.1，绝不可回退 127.0.0.1 假通过。
    let report =
        run_stage2_controlled_probe(driver.as_ref(), &policy, &fw, None, &StopToken::default());
    assert_eq!(report.phase, WifiSelfTestPhase::Failed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Failed.as_str()
    );
    assert_eq!(report.steps[6].status, SelfTestStepStatus::Failed);
    assert!(guard_dropped.load(Ordering::Acquire));
}

#[test]
fn stage2_cleanup_primary_loss_marks_unstable_instead_of_false_pass() {
    struct CleanupBreakDriver {
        guard_dropped: Arc<AtomicBool>,
    }
    impl WifiP2pDriver for CleanupBreakDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }
        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                vendor: WifiVendor::Intel,
                bus_type: WifiBusType::Pcie,
                driver_version: Some("23.50.0.1".into()),
                os_version: Some("Windows 11".into()),
                adapter_fingerprint: "fixture-cleanup-break-fp".into(),
                sta_go: CapabilityState::Advertised,
                ..Default::default()
            }
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            Some(WifiInterfaceInfo {
                state: WifiConnectionState::Connected,
                frequency_mhz: 5745,
                ..Default::default()
            })
        }
        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            let broken = self.guard_dropped.load(Ordering::Acquire);
            Some(PrimaryNetworkSnapshot {
                connected: !broken,
                interface: NetworkInterfaceId("wlan0".into()),
                network_fingerprint: [0x44; 32],
                local_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
                default_route: (!broken).then(|| RouteInfo {
                    interface: NetworkInterfaceId("wlan0".into()),
                    gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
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
            Ok(P2pHostedGroup {
                ssid: "DIRECT-fixture".into(),
                passphrase: "fixture-pass".into(),
                local_addr: Ipv4Addr::new(192, 0, 2, 1),
                interface: NetworkInterfaceId("p2p-virt0".into()),
                channel_or_freq: 5745,
                mac_addr: String::new(),
                guard: Box::new(DummyGuard(Arc::clone(&self.guard_dropped))),
            })
        }
    }

    let driver = Arc::new(CleanupBreakDriver {
        guard_dropped: Arc::new(AtomicBool::new(false)),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto);
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &FirewallProfileSnapshot::default(),
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Failed);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Unstable.as_str()
    );
    assert_eq!(report.steps[9].status, SelfTestStepStatus::Failed);
    assert!(report.primary_interruptions >= 1);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Unstable
    );
}

#[test]
fn self_test_manager_generation_prevents_stale_finish_from_clobbering_new_run() {
    let mgr = WifiSelfTestManager::default();
    let (gen1, stop1) = mgr.begin(2, WifiSelfTestPhase::RunningStage2);
    assert!(!stop1.is_stopped());

    let cancelled = mgr.cancel();
    assert!(stop1.is_stopped());
    assert_eq!(cancelled.phase, WifiSelfTestPhase::Cancelled);

    let (gen2, stop2) = mgr.begin(2, WifiSelfTestPhase::RunningStage2);
    assert!(gen2 > gen1);
    assert!(!stop2.is_stopped());

    // 旧任务延迟退出调用 finish(gen1, ...)：既不能覆盖 gen2 报告，也不能清除 gen2 的取消令牌。
    let stale_report = WifiSelfTestReport {
        phase: WifiSelfTestPhase::Failed,
        stage: 2,
        steps: Vec::new(),
        verification_grade: WifiSelfTestGrade::Failed.as_str().into(),
        primary_interruptions: 0,
        summary: "旧任务结果".into(),
    };
    let after_stale = mgr.finish(gen1, stale_report);
    assert_eq!(after_stale.phase, WifiSelfTestPhase::RunningStage2);
    assert_eq!(mgr.report().phase, WifiSelfTestPhase::RunningStage2);

    // 此时再次 cancel 仍能准确触发 stop2。
    let _ = mgr.cancel();
    assert!(stop2.is_stopped());
}

#[test]
fn stage2_lan_only_mode_skips_virtual_go_without_fault_or_interruption() {
    use std::sync::atomic::AtomicUsize;

    struct CountingGoDriver {
        host_calls: AtomicUsize,
    }
    struct NoopGuard;
    impl P2pJoinGuard for NoopGuard {}
    impl WifiP2pDriver for CountingGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }
        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                adapter_fingerprint: "fixture-lan-only-selftest".into(),
                sta_go: CapabilityState::Advertised,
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
        fn host_group(
            &self,
            _: &P2pHostConfig,
            _: StopToken,
        ) -> anyhow::Result<P2pHostedGroup> {
            self.host_calls.fetch_add(1, Ordering::Release);
            Ok(P2pHostedGroup {
                ssid: "DIRECT-fixture".into(),
                passphrase: "fixture-pass".into(),
                local_addr: Ipv4Addr::new(192, 0, 2, 1),
                interface: NetworkInterfaceId("p2p-virt0".into()),
                channel_or_freq: 5745,
                mac_addr: String::new(),
                guard: Box::new(NoopGuard),
            })
        }
    }

    struct LanOnlyHost;
    impl HostAdapter for LanOnlyHost {
        fn snapshot(&self) -> interconnect_core::sdk::host_adapter::HostSnapshot {
            unreachable!()
        }
        fn hardware_descriptor(&self) -> interconnect_core::sdk::HardwareDescriptor {
            unreachable!()
        }
        fn local_interfaces(
            &self,
        ) -> Vec<interconnect_core::sdk::host_adapter::LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(
            &self,
        ) -> interconnect_core::sdk::host_adapter::LocalNetworkIdentity {
            Default::default()
        }
        fn wifi_direct_mode(&self) -> WifiDirectMode {
            WifiDirectMode::LanOnly
        }
    }

    let driver = Arc::new(CountingGoDriver {
        host_calls: AtomicUsize::new(0),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto)
        .with_host(Arc::new(LanOnlyHost));
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &FirewallProfileSnapshot::default(),
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert_eq!(
        driver.host_calls.load(Ordering::Acquire),
        0,
        "LanOnly 模式下阶段 2 自检严禁调用 driver.host_group()"
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Cancelled);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Cancelled.as_str()
    );
    assert_eq!(report.primary_interruptions, 0);
    assert_eq!(policy.primary_interruption_count(), 0);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Advertised
    );
}

#[test]
fn stage2_mid_run_switch_to_lan_only_revokes_cleanly_without_counting_interruption_or_unstable() {
    use std::sync::Mutex;

    struct SwitchableModeHost {
        mode: Mutex<WifiDirectMode>,
    }
    impl HostAdapter for SwitchableModeHost {
        fn snapshot(&self) -> interconnect_core::sdk::host_adapter::HostSnapshot {
            unreachable!()
        }
        fn hardware_descriptor(&self) -> interconnect_core::sdk::HardwareDescriptor {
            unreachable!()
        }
        fn local_interfaces(
            &self,
        ) -> Vec<interconnect_core::sdk::host_adapter::LocalInterfaceInfo> {
            Vec::new()
        }
        fn local_network_identity(
            &self,
        ) -> interconnect_core::sdk::host_adapter::LocalNetworkIdentity {
            Default::default()
        }
        fn wifi_direct_mode(&self) -> WifiDirectMode {
            *self.mode.lock().unwrap()
        }
    }

    struct DropFlagGuard(Arc<AtomicBool>);
    impl P2pJoinGuard for DropFlagGuard {}
    impl Drop for DropFlagGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    struct ModeRevokingGoDriver {
        host: Arc<SwitchableModeHost>,
        hosted_dropped: Arc<AtomicBool>,
    }
    impl WifiP2pDriver for ModeRevokingGoDriver {
        fn capabilities(&self) -> P2pCapabilities {
            P2pCapabilities {
                join_legacy_ap: true,
                discover_group: true,
                host_autonomous_go: true,
            }
        }
        fn concurrency_capabilities(&self) -> WifiConcurrencyCapabilities {
            WifiConcurrencyCapabilities {
                adapter_fingerprint: "fixture-midrun-lanonly".into(),
                sta_go: CapabilityState::Advertised,
                ..Default::default()
            }
        }
        fn local_wifi_info(&self) -> Option<WifiInterfaceInfo> {
            None
        }
        fn snapshot_primary_network(&self) -> Option<PrimaryNetworkSnapshot> {
            Some(PrimaryNetworkSnapshot {
                connected: true,
                interface: NetworkInterfaceId("wlan0".into()),
                network_fingerprint: [0x66; 32],
                local_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))],
                default_route: Some(RouteInfo {
                    interface: NetworkInterfaceId("wlan0".into()),
                    gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                    metric: 20,
                }),
                frequency_mhz: Some(5745),
                connectivity: ConnectivityState::Online,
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
            // 模拟建组完成后用户在设置中将直连模式切换为 LanOnly（触发 PermissionRevoked）。
            *self.host.mode.lock().unwrap() = WifiDirectMode::LanOnly;
            Ok(P2pHostedGroup {
                ssid: "DIRECT-fixture".into(),
                passphrase: "fixture-pass".into(),
                local_addr: Ipv4Addr::new(192, 0, 2, 1),
                interface: NetworkInterfaceId("p2p-virt0".into()),
                channel_or_freq: 5745,
                mac_addr: String::new(),
                guard: Box::new(DropFlagGuard(Arc::clone(&self.hosted_dropped))),
            })
        }
    }

    let host = Arc::new(SwitchableModeHost {
        mode: Mutex::new(WifiDirectMode::ConcurrentOnly),
    });
    let dropped = Arc::new(AtomicBool::new(false));
    let driver = Arc::new(ModeRevokingGoDriver {
        host: Arc::clone(&host),
        hosted_dropped: Arc::clone(&dropped),
    });
    let policy = P2pPolicy::new(driver.clone(), P2pPreference::Auto).with_host(host);
    let report = run_stage2_controlled_probe_with_binder(
        driver.as_ref(),
        &policy,
        &FirewallProfileSnapshot::default(),
        None,
        &StopToken::default(),
        |_| Ok(()),
    );
    assert!(
        dropped.load(Ordering::Acquire),
        "许可撤销后必须立即释放虚拟 GO 守卫"
    );
    assert_eq!(report.phase, WifiSelfTestPhase::Cancelled);
    assert_eq!(
        report.verification_grade,
        WifiSelfTestGrade::Cancelled.as_str()
    );
    assert_eq!(report.primary_interruptions, 0);
    assert_eq!(policy.primary_interruption_count(), 0);
    assert_eq!(
        policy.effective_concurrency_capabilities().sta_go,
        CapabilityState::Advertised
    );
}
