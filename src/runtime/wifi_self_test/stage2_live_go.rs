//! 无线网卡兼容性自检阶段 2：10 步受控并发建组实测（全程主网保护与自动清理）。

use super::step;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
};
use interconnect_core::driver_api::{
    wifi_p2p::{
        CapabilityState, NetworkAnomaly, P2pAction, P2pHostConfig, P2pPrimaryNetworkError,
        WifiDirectMode, WifiP2pDriver,
    },
    StopToken,
};
use interconnect_core::sdk::{protocol::p2p::ProtectionVerdict, P2pPolicy, P2pPreference};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// 真实绑定虚拟网卡 IPv4 地址校验本地 UDP 监听能力；严禁回退至回环地址掩盖绑定失败。
fn bind_virtual_adapter_udp(addr: Ipv4Addr) -> std::io::Result<()> {
    let socket = UdpSocket::bind(SocketAddr::from((addr, 0)))?;
    let bound = socket.local_addr()?;
    if bound.ip() == IpAddr::V4(addr) && bound.port() != 0 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            "绑定的本地 UDP 地址与虚拟网卡地址不一致",
        ))
    }
}

/// 执行阶段 2 受控并发实测的纯核心逻辑（便于离线单测注入模拟驱动与主网故障）。
pub(crate) fn run_stage2_controlled_probe(
    driver: &dyn WifiP2pDriver,
    policy: &P2pPolicy,
    firewall: &crate::platform::firewall::FirewallProfileSnapshot,
    authenticated_peer_probe: Option<bool>,
    stop: &StopToken,
) -> WifiSelfTestReport {
    run_stage2_controlled_probe_with_binder(
        driver,
        policy,
        firewall,
        authenticated_peer_probe,
        stop,
        bind_virtual_adapter_udp,
    )
}

pub(super) fn run_stage2_controlled_probe_with_binder(
    driver: &dyn WifiP2pDriver,
    policy: &P2pPolicy,
    firewall: &crate::platform::firewall::FirewallProfileSnapshot,
    authenticated_peer_probe: Option<bool>,
    stop: &StopToken,
    udp_binder: impl FnOnce(Ipv4Addr) -> std::io::Result<()>,
) -> WifiSelfTestReport {
    let mut steps = Vec::with_capacity(10);
    let mut primary_interruptions = 0u32;

    if stop.is_stopped() {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Cancelled,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
            primary_interruptions,
            summary: tr!(wifi::stage_2_self_test_cancelled).into(),
        };
    }

    // 1. 主网基线快照
    driver.invalidate_probe_cache();
    let mut guard = policy.begin_network_protection();
    let baseline = guard.baseline().cloned();
    steps.push(match &baseline {
        Some(snap) => step(
            1,
            stage2_title(1),
            SelfTestStepStatus::Passed,
            tr!(
                wifi::primary_network,
                interface = snap.interface.0,
                connected = if snap.connected {
                    tr!(wifi::associated)
                } else {
                    tr!(wifi::not_associated)
                },
                route = if snap.default_route.is_some() {
                    tr!(wifi::route_present)
                } else {
                    tr!(wifi::none)
                },
            ),
        ),
        None => step(
            1,
            stage2_title(1),
            SelfTestStepStatus::Warning,
            tr!(wifi::no_primary_snapshot),
        ),
    });

    // 2. Wi-Fi Direct 模式与能力复核（仅局域网或禁用直连时严禁调用驱动建组）
    if policy.effective_wifi_direct_mode() == WifiDirectMode::LanOnly
        || policy.p2p_preference() == P2pPreference::Never
    {
        steps.push(step(
            2,
            stage2_title(2),
            SelfTestStepStatus::Skipped,
            tr!(wifi::lan_only),
        ));
        return permission_revoked_stage2(
            steps,
            tr!(wifi::skipped_in_lan_only_mode),
            tr!(wifi::policy_disabled),
        );
    }

    let caps = policy.effective_concurrency_capabilities();
    let can_host_go =
        driver.capabilities().host_autonomous_go && caps.sta_go.is_usable_for_concurrent();
    if !can_host_go {
        steps.push(step(
            2,
            stage2_title(2),
            SelfTestStepStatus::Failed,
            tr!(wifi::go_unavailable, caps.sta_go.as_str()),
        ));
        for idx in 3..=10u8 {
            steps.push(step(
                idx,
                stage2_title(idx),
                SelfTestStepStatus::Skipped,
                tr!(wifi::concurrency_skipped),
            ));
        }
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Unsupported.as_str().into(),
            primary_interruptions,
            summary: tr!(wifi::concurrency_unavailable).into(),
        };
    }
    steps.push(step(
        2,
        stage2_title(2),
        SelfTestStepStatus::Passed,
        tr!(wifi::go_available, caps.sta_go.as_str()),
    ));

    if stop.is_stopped() {
        return cancelled_stage2(steps, primary_interruptions);
    }
    if policy.effective_wifi_direct_mode() == WifiDirectMode::LanOnly
        || policy.p2p_preference() == P2pPreference::Never
    {
        return permission_revoked_stage2(
            steps,
            tr!(wifi::skip_lan_only),
            tr!(wifi::lan_only_aborted),
        );
    }

    // 3. 创建临时虚拟网卡 Autonomous GO
    let host_cfg = P2pHostConfig {
        readiness_timeout: policy.effective_readiness_timeout(),
        ..Default::default()
    };
    let hosted = match driver.host_group(&host_cfg, stop.clone()) {
        Ok(group) => {
            steps.push(step(
                3,
                stage2_title(3),
                SelfTestStepStatus::Passed,
                tr!(wifi::group_created, group.interface.0),
            ));
            group
        }
        Err(err) => {
            let revoked = policy.effective_wifi_direct_mode() == WifiDirectMode::LanOnly
                || policy.p2p_preference() == P2pPreference::Never
                || err
                    .downcast_ref::<P2pPrimaryNetworkError>()
                    .is_some_and(|e| !e.anomaly.marks_adapter_unstable());
            if revoked {
                steps.push(step(
                    3,
                    stage2_title(3),
                    SelfTestStepStatus::Skipped,
                    tr!(wifi::revoked_during_hosting),
                ));
                return permission_revoked_stage2(
                    steps,
                    tr!(wifi::skip_revoked),
                    tr!(wifi::lan_only_stopped),
                );
            }
            steps.push(step(
                3,
                stage2_title(3),
                SelfTestStepStatus::Failed,
                tr!(wifi::group_failed, err),
            ));
            // 建组失败后立即从结构化驱动错误或主网保护守卫提取异常，确保驱动自清理后仍触发熔断。
            if policy
                .record_driver_error_anomaly(P2pAction::HostAutonomousGo, &err, Some(&mut guard))
                .is_some()
            {
                primary_interruptions = primary_interruptions.saturating_add(1);
            }
            for idx in 4..=10u8 {
                steps.push(step(
                    idx,
                    stage2_title(idx),
                    SelfTestStepStatus::Skipped,
                    tr!(wifi::skipped_virtual_group_hosting_failed),
                ));
            }
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Failed,
                stage: 2,
                steps,
                verification_grade: if primary_interruptions > 0 {
                    WifiSelfTestGrade::Unstable.as_str().into()
                } else {
                    WifiSelfTestGrade::Failed.as_str().into()
                },
                primary_interruptions,
                summary: tr!(wifi::group_failed_protected).into(),
            };
        }
    };

    // 4. 校验虚拟网卡非 APIPA 私网 IPv4 与实测信道
    let valid_ip = !hosted.local_addr.is_link_local() && !hosted.local_addr.is_unspecified();
    let local_go_addr = hosted.local_addr;
    if valid_ip {
        steps.push(step(
            4,
            stage2_title(4),
            SelfTestStepStatus::Passed,
            tr!(
                wifi::private_address,
                if hosted.channel_or_freq > 0 {
                    hosted.channel_or_freq.to_string()
                } else {
                    tr!(wifi::os_assigned).into()
                }
            ),
        ));
    } else {
        steps.push(step(
            4,
            stage2_title(4),
            SelfTestStepStatus::Failed,
            tr!(wifi::invalid_address),
        ));
    }

    if stop.is_stopped() {
        drop(hosted);
        return cancelled_stage2(steps, primary_interruptions);
    }

    // 5. 复核主 Wi-Fi 关联保持状态
    let mut main_healthy = true;
    match policy.poll_network_protection(&mut guard) {
        ProtectionVerdict::Healthy => {
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Passed,
                tr!(wifi::association_stable),
            ));
        }
        ProtectionVerdict::ThrottleTransfer { factor_pct } => {
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Warning,
                tr!(wifi::throttled, factor_pct),
            ));
        }
        ProtectionVerdict::RespectUserWifiSwitch { .. } => {
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Warning,
                tr!(wifi::manual_wifi_change),
            ));
        }
        ProtectionVerdict::AbortAndRecover {
            anomaly,
            mark_unstable,
            ..
        } => {
            // 严格区分用户撤销直连许可（例如切换至仅局域网模式）与真实主网故障：
            // 许可撤销只中止并清理临时虚拟接口，绝不计入主网中断次数，也不得标记 Unstable 熔断。
            if !mark_unstable || !anomaly.marks_adapter_unstable() {
                drop(hosted);
                steps.push(step(
                    5,
                    stage2_title(5),
                    SelfTestStepStatus::Skipped,
                    tr!(wifi::permission_revoked),
                ));
                return permission_revoked_stage2(
                    steps,
                    tr!(wifi::skip_revoked),
                    tr!(wifi::lan_only_cleanup),
                );
            }
            main_healthy = false;
            primary_interruptions = primary_interruptions.saturating_add(1);
            policy.record_concurrent_session_unstable(P2pAction::HostAutonomousGo, anomaly);
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Failed,
                tr!(wifi::unstable_hosting, anomaly),
            ));
        }
    }

    // 6. 复核默认路由与原网出口保持校验
    let route_ok = match (&baseline, driver.snapshot_primary_network()) {
        (Some(base), Some(cur)) => match (&base.default_route, &cur.default_route) {
            (Some(br), Some(cr)) => br.interface == cr.interface,
            (None, _) => true,
            (Some(_), None) => false,
        },
        _ => true,
    };
    if route_ok {
        steps.push(step(
            6,
            stage2_title(6),
            SelfTestStepStatus::Passed,
            tr!(wifi::route_unchanged),
        ));
    } else {
        main_healthy = false;
        primary_interruptions = primary_interruptions.saturating_add(1);
        policy.record_concurrent_session_unstable(
            P2pAction::HostAutonomousGo,
            NetworkAnomaly::DefaultRouteHijacked,
        );
        steps.push(step(
            6,
            stage2_title(6),
            SelfTestStepStatus::Failed,
            tr!(wifi::route_changed),
        ));
    }

    // 7. 本地 KCP UDP 监听端口绑定与防火墙状态校验（必须真实绑定虚拟网卡地址，严禁回退回环地址）
    let bind_result = if valid_ip {
        udp_binder(local_go_addr)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            tr!(wifi::no_private_address),
        ))
    };
    let step7_ok = bind_result.is_ok();
    if step7_ok {
        let fw_warn = firewall.supported && firewall.probe_ok && !firewall.public_allowed;
        steps.push(step(
            7,
            stage2_title(7),
            if fw_warn {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            if fw_warn {
                tr!(wifi::udp_firewall_warning)
            } else {
                tr!(wifi::udp_ready)
            },
        ));
    } else {
        let err_detail = bind_result
            .err()
            .map(|e| tr!(wifi::udp_bind_failed, e))
            .unwrap_or_else(|| {
                tr!(wifi::bind_failed)
                .into()
            });
        steps.push(step(
            7,
            stage2_title(7),
            SelfTestStepStatus::Failed,
            err_detail,
        ));
    }

    // 8 & 9. 可选已认证手机闭环与稳定性探测
    let phone_verified = match authenticated_peer_probe {
        Some(true) if valid_ip && main_healthy && step7_ok => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Passed,
                tr!(wifi::phone_handshake_complete),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Passed,
                tr!(wifi::round_trip_ok),
            ));
            true
        }
        Some(false) => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Warning,
                tr!(wifi::phone_handshake_incomplete),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Skipped,
                tr!(wifi::skip_stability),
            ));
            false
        }
        _ => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Skipped,
                tr!(wifi::phone_verification_hint),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Skipped,
                tr!(wifi::peer_checks_skipped),
            ));
            false
        }
    };

    // 10. 显式释放临时虚拟接口并复核主网（清理阶段触发主网异常必须计入失败并熔断，绝不假通过；
    //     若仅因用户切换至仅局域网导致许可撤销，则按取消收口且不计入主网中断）
    drop(hosted);
    let mut cleanup_ok = true;
    match policy.poll_network_protection(&mut guard) {
        ProtectionVerdict::AbortAndRecover {
            anomaly,
            mark_unstable,
            ..
        } if !mark_unstable
            || anomaly == NetworkAnomaly::PermissionRevoked
            || !anomaly.marks_adapter_unstable() =>
        {
            steps.push(step(
                10,
                stage2_title(10),
                SelfTestStepStatus::Passed,
                tr!(wifi::released_policy_changed),
            ));
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Cancelled,
                stage: 2,
                steps,
                verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
                primary_interruptions: 0,
                summary: tr!(wifi::lan_only_cleanup).into(),
            };
        }
        ProtectionVerdict::AbortAndRecover {
            anomaly,
            mark_unstable,
            ..
        } => {
            cleanup_ok = false;
            main_healthy = false;
            primary_interruptions = primary_interruptions.saturating_add(1);
            if mark_unstable {
                policy.record_concurrent_session_unstable(P2pAction::HostAutonomousGo, anomaly);
            }
            steps.push(step(
                10,
                stage2_title(10),
                SelfTestStepStatus::Failed,
                tr!(wifi::unstable_cleanup, anomaly.as_str()),
            ));
        }
        _ => {
            steps.push(step(
                10,
                stage2_title(10),
                SelfTestStepStatus::Passed,
                tr!(wifi::released),
            ));
        }
    }

    if primary_interruptions > 0 || !main_healthy || !cleanup_ok {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Unstable.as_str().into(),
            primary_interruptions,
            summary: tr!(wifi::unstable_interruptions, primary_interruptions),
        };
    }

    if !valid_ip || !step7_ok {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Failed.as_str().into(),
            primary_interruptions,
            summary: tr!(wifi::address_check_failed).into(),
        };
    }

    if phone_verified {
        policy.record_concurrent_session_verified(P2pAction::HostAutonomousGo);
        WifiSelfTestReport {
            phase: WifiSelfTestPhase::Completed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Verified.as_str().into(),
            primary_interruptions: 0,
            summary: tr!(wifi::phone_verified).into(),
        }
    } else {
        policy.record_local_go_self_test_verified();
        let already_verified =
            policy.effective_concurrency_capabilities().sta_go == CapabilityState::Verified;
        if already_verified {
            WifiSelfTestReport {
                phase: WifiSelfTestPhase::Completed,
                stage: 2,
                steps,
                verification_grade: WifiSelfTestGrade::Verified.as_str().into(),
                primary_interruptions: 0,
                summary: tr!(wifi::previous_result_kept).into(),
            }
        } else {
            WifiSelfTestReport {
                phase: WifiSelfTestPhase::Completed,
                stage: 2,
                steps,
                verification_grade: WifiSelfTestGrade::LocalGoVerified.as_str().into(),
                primary_interruptions: 0,
                summary: tr!(wifi::local_ready).into(),
            }
        }
    }
}

fn stage2_title(index: u8) -> &'static str {
    match index {
        1 => tr!(wifi::capture_primary_network_baseline),
        2 => tr!(wifi::check_wifi_direct_hotspot_conflicts),
        3 => tr!(wifi::create_temporary_autonomous_go),
        4 => tr!(wifi::verify_virtual_ipv4_and_channel),
        5 => tr!(wifi::verify_primary_wifi_stability),
        6 => tr!(wifi::verify_default_route_preservation),
        7 => tr!(wifi::verify_local_kcp_udp_bind_firewall),
        8 => tr!(wifi::phone_handshake_test),
        9 => tr!(wifi::stability_test),
        _ => tr!(wifi::clean_up_virtual_interface_verify),
    }
}

fn cancelled_stage2(
    mut steps: Vec<WifiSelfTestStep>,
    primary_interruptions: u32,
) -> WifiSelfTestReport {
    let next_idx = (steps.len() as u8).saturating_add(1);
    for idx in next_idx..=10 {
        steps.push(step(
            idx,
            stage2_title(idx),
            SelfTestStepStatus::Skipped,
            tr!(wifi::cancelled_by_user),
        ));
    }
    WifiSelfTestReport {
        phase: WifiSelfTestPhase::Cancelled,
        stage: 2,
        steps,
        verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
        primary_interruptions,
        summary: tr!(wifi::live_cancelled).into(),
    }
}
fn permission_revoked_stage2(
    mut steps: Vec<WifiSelfTestStep>,
    skip_detail: &'static str,
    summary: &'static str,
) -> WifiSelfTestReport {
    let next_idx = (steps.len() as u8).saturating_add(1);
    for idx in next_idx..=10 {
        steps.push(step(
            idx,
            stage2_title(idx),
            SelfTestStepStatus::Skipped,
            skip_detail,
        ));
    }
    WifiSelfTestReport {
        phase: WifiSelfTestPhase::Cancelled,
        stage: 2,
        steps,
        verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
        primary_interruptions: 0,
        summary: summary.into(),
    }
}
