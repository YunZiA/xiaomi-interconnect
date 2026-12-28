//! 无线网卡兼容性自检阶段 2：10 步受控并发建组实测（全程主网保护与自动清理）。

use super::step;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
};
use crate::i18n::{current_locale, tr, Locale};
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
            summary: tr("阶段 2 自检已取消", "Stage 2 self-test cancelled").into(),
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
            match current_locale() {
                Locale::ZhCn => format!(
                    "主接口 {}，关联状态={}，默认路由={}",
                    snap.interface.0,
                    if snap.connected { "已连接" } else { "未连接" },
                    if snap.default_route.is_some() {
                        "存在"
                    } else {
                        "无"
                    }
                ),
                Locale::EnUs => format!(
                    "Primary {}, associated={}, default route={}",
                    snap.interface.0,
                    if snap.connected { "yes" } else { "no" },
                    if snap.default_route.is_some() {
                        "present"
                    } else {
                        "none"
                    }
                ),
            },
        ),
        None => step(
            1,
            stage2_title(1),
            SelfTestStepStatus::Warning,
            tr(
                "当前平台未返回主网络快照，将以保守模式执行检测",
                "Platform did not return a primary network snapshot; running conservatively",
            ),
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
            tr(
                "当前直连模式为「仅使用局域网」（或已禁用 Wi-Fi Direct），未建立临时虚拟网卡",
                "Direct mode is set to LAN Only (or Wi-Fi Direct is disabled); skipped virtual adapter test",
            ),
        ));
        return permission_revoked_stage2(
            steps,
            tr(
                "仅局域网模式下跳过虚拟网卡实测",
                "Skipped in LAN Only mode",
            ),
            tr(
                "当前处于「仅使用局域网」模式，已跳过虚拟网卡建组实测；如需验证并发直连能力，请先切换为智能连接模式",
                "Currently in LAN Only mode; skipped virtual adapter test. Switch to Smart Connection to test concurrency.",
            ),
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
            match current_locale() {
                Locale::ZhCn => format!(
                    "当前驱动不支持或已熔断不切主网的 Autonomous GO（sta_go={}）",
                    caps.sta_go.as_str()
                ),
                Locale::EnUs => format!(
                    "Driver does not support or tripped circuit breaker for concurrent Autonomous GO (sta_go={})",
                    caps.sta_go.as_str()
                ),
            },
        ));
        for idx in 3..=10u8 {
            steps.push(step(
                idx,
                stage2_title(idx),
                SelfTestStepStatus::Skipped,
                tr(
                    "前置并发建组能力不满足，跳过",
                    "Skipped: prerequisite concurrency capability unavailable",
                ),
            ));
        }
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Unsupported.as_str().into(),
            primary_interruptions,
            summary: tr(
                "当前无线网卡不支持不切主网的并发建组，建议优先使用同一局域网",
                "This Wi-Fi adapter does not support concurrent group hosting without dropping primary Wi-Fi; prefer using the same LAN",
            )
            .into(),
        };
    }
    steps.push(step(
        2,
        stage2_title(2),
        SelfTestStepStatus::Passed,
        match current_locale() {
            Locale::ZhCn => format!("Autonomous GO 可用（当前状态：{}）", caps.sta_go.as_str()),
            Locale::EnUs => format!("Autonomous GO available (state: {})", caps.sta_go.as_str()),
        },
    ));

    if stop.is_stopped() {
        return cancelled_stage2(steps, primary_interruptions);
    }
    if policy.effective_wifi_direct_mode() == WifiDirectMode::LanOnly
        || policy.p2p_preference() == P2pPreference::Never
    {
        return permission_revoked_stage2(
            steps,
            tr(
                "直连模式已切换为仅局域网，跳过虚拟建组",
                "Switched to LAN Only; skipped virtual group",
            ),
            tr(
                "直连模式已切换为仅局域网，已中止阶段 2 自检（未计入主网中断）",
                "Switched to LAN Only; Stage 2 test aborted (not counted as a primary interruption)",
            ),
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
                match current_locale() {
                    Locale::ZhCn => format!("虚拟接口 {} 建组成功", group.interface.0),
                    Locale::EnUs => format!(
                        "Virtual interface {} hosted group successfully",
                        group.interface.0
                    ),
                },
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
                    tr(
                        "建组期间直连许可已撤销，已跳过虚拟网卡建组",
                        "Direct permission revoked during hosting; skipped",
                    ),
                ));
                return permission_revoked_stage2(
                    steps,
                    tr(
                        "直连许可已撤销，跳过后续探测",
                        "Direct permission revoked; skipped remaining steps",
                    ),
                    tr(
                        "自检期间直连模式已切换为仅局域网，已安全中止实测（不计入主网中断）",
                        "Switched to LAN Only during test; safely aborted (not counted as a primary interruption)",
                    ),
                );
            }
            steps.push(step(
                3,
                stage2_title(3),
                SelfTestStepStatus::Failed,
                match current_locale() {
                    Locale::ZhCn => format!("建组失败：{err}"),
                    Locale::EnUs => format!("Group hosting failed: {err}"),
                },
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
                    tr(
                        "虚拟建组未成功，跳过后续步骤",
                        "Skipped: virtual group hosting failed",
                    ),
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
                summary: tr(
                    "虚拟网卡建组失败，已保护主网络并中止实测",
                    "Virtual adapter group hosting failed; primary network protected and test aborted",
                )
                .into(),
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
            match current_locale() {
                Locale::ZhCn => format!(
                    "取得有效私网 IPv4，实测频率/信道={}",
                    if hosted.channel_or_freq > 0 {
                        hosted.channel_or_freq.to_string()
                    } else {
                        "系统自主分配".into()
                    }
                ),
                Locale::EnUs => format!(
                    "Valid private IPv4 acquired, freq/channel={}",
                    if hosted.channel_or_freq > 0 {
                        hosted.channel_or_freq.to_string()
                    } else {
                        "OS-assigned".into()
                    }
                ),
            },
        ));
    } else {
        steps.push(step(
            4,
            stage2_title(4),
            SelfTestStepStatus::Failed,
            tr(
                "虚拟接口仅获得无效或 APIPA（169.254.x.x）地址",
                "Virtual interface only received an invalid or APIPA (169.254.x.x) address",
            ),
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
                tr(
                    "主 Wi-Fi 关联状态保持稳定，零中断",
                    "Primary Wi-Fi remained stable with zero interruptions",
                ),
            ));
        }
        ProtectionVerdict::ThrottleTransfer { factor_pct } => {
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Warning,
                match current_locale() {
                    Locale::ZhCn => {
                        format!("主网未断开但观测到质量波动，建议速率配额退让至 {factor_pct}%")
                    }
                    Locale::EnUs => format!(
                        "Primary Wi-Fi stayed up with quality fluctuation; throttling airtime to {factor_pct}%"
                    ),
                },
            ));
        }
        ProtectionVerdict::RespectUserWifiSwitch { .. } => {
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Warning,
                tr(
                    "检测到用户手动切换 Wi-Fi，已尊重用户操作并停止旧网恢复",
                    "Detected manual Wi-Fi switch; respecting user choice",
                ),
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
                    tr(
                        "自检期间直连许可被撤销（如切换至仅局域网模式），已立即中止并释放临时虚拟接口",
                        "Direct permission revoked during test; aborted and released virtual interface",
                    ),
                ));
                return permission_revoked_stage2(
                    steps,
                    tr(
                        "直连许可已撤销，跳过后续探测",
                        "Direct permission revoked; skipped remaining steps",
                    ),
                    tr(
                        "自检期间直连模式已切换为仅局域网，已安全清理临时虚拟接口（不计入主网中断）",
                        "Switched to LAN Only during test; cleaned up virtual interface (not counted as a primary interruption)",
                    ),
                );
            }
            main_healthy = false;
            primary_interruptions = primary_interruptions.saturating_add(1);
            policy.record_concurrent_session_unstable(P2pAction::HostAutonomousGo, anomaly);
            steps.push(step(
                5,
                stage2_title(5),
                SelfTestStepStatus::Failed,
                match current_locale() {
                    Locale::ZhCn => {
                        format!("建组期间触发主网络异常（{anomaly:?}），已记录 Unstable 熔断")
                    }
                    Locale::EnUs => format!(
                        "Primary network anomaly ({anomaly:?}) during hosting; marked Unstable"
                    ),
                },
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
            tr(
                "原默认路由出口未被 P2P 虚拟接口抢占",
                "Default route was not hijacked by the P2P interface",
            ),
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
            tr(
                "检测到默认路由出口变化，已立即中止并释放虚拟接口",
                "Default route changed; aborted and released virtual interface",
            ),
        ));
    }

    // 7. 本地 KCP UDP 监听端口绑定与防火墙状态校验（必须真实绑定虚拟网卡地址，严禁回退回环地址）
    let bind_result = if valid_ip {
        udp_binder(local_go_addr)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            tr(
                "虚拟网卡未获取有效私网 IPv4 地址",
                "Virtual adapter did not obtain a valid private IPv4 address",
            ),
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
                tr(
                    "本地 UDP 端口绑定成功，但 Windows 公用网络防火墙未放行本程序，建议点击一键放行",
                    "Local UDP bind succeeded, but Windows Public Firewall blocks this app; click Allow in Firewall",
                )
            } else {
                tr(
                    "本地 UDP 监听端口绑定正常，防火墙状态满足入站要求",
                    "Local UDP listener bound cleanly and firewall allows inbound traffic",
                )
            },
        ));
    } else {
        let err_detail = bind_result
            .err()
            .map(|e| match current_locale() {
                Locale::ZhCn => format!("无法在虚拟网卡地址上绑定本地 UDP 监听端口：{e}"),
                Locale::EnUs => format!("Failed to bind local UDP listener on virtual adapter: {e}"),
            })
            .unwrap_or_else(|| {
                tr(
                    "无法在虚拟网卡地址上绑定本地 UDP 监听端口",
                    "Failed to bind local UDP listener on virtual adapter",
                )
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
                tr(
                    "已认证手机完成直连握手闭环",
                    "Authenticated phone completed direct handshake",
                ),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Passed,
                tr(
                    "小样本往返时延正常，主网零中断",
                    "Sample RTT healthy with zero primary interruptions",
                ),
            ));
            true
        }
        Some(false) => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Warning,
                tr(
                    "在线手机未能完成直连握手闭环，仅按本机建组等级评定",
                    "Online phone did not complete direct handshake; graded at local hosting level",
                ),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Skipped,
                tr(
                    "前置对端握手未完成，跳过稳定性探测",
                    "Skipped: peer handshake did not complete",
                ),
            ));
            false
        }
        _ => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Skipped,
                tr(
                    "本机自检不主动发起手机业务弹窗；首次与已认证手机完成并发互传或投屏后将自动晋升 Verified",
                    "Local self-test does not prompt phones; promoted to Verified after first concurrent transfer or mirror",
                ),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Skipped,
                tr(
                    "本机自检不打扰手机业务，跳过对端往返与投屏探测",
                    "Skipped peer RTT and mirroring probe during local self-test",
                ),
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
                tr(
                    "临时虚拟接口已彻底释放；检测到直连模式已切换为仅局域网，本次自检按取消收口",
                    "Virtual interface released; switched to LAN Only so test concluded as cancelled",
                ),
            ));
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Cancelled,
                stage: 2,
                steps,
                verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
                primary_interruptions: 0,
                summary: tr(
                    "自检期间直连模式已切换为仅局域网，已安全清理临时虚拟接口（不计入主网中断）",
                    "Switched to LAN Only during test; cleaned up virtual interface (not counted as a primary interruption)",
                )
                .into(),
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
                match current_locale() {
                    Locale::ZhCn => format!(
                        "释放临时虚拟接口后检测到主网络异常（{}），已记录 Unstable 熔断",
                        anomaly.as_str()
                    ),
                    Locale::EnUs => format!(
                        "Primary network anomaly ({}) detected after releasing virtual interface; marked Unstable",
                        anomaly.as_str()
                    ),
                },
            ));
        }
        _ => {
            steps.push(step(
                10,
                stage2_title(10),
                SelfTestStepStatus::Passed,
                tr(
                    "临时虚拟接口与守卫已彻底释放，主网正常",
                    "Virtual interface and guard released; primary network healthy",
                ),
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
            summary: match current_locale() {
                Locale::ZhCn => format!(
                    "并发实测触发 {primary_interruptions} 次主网络中断，已将本网卡标记为 Unstable 熔断以保护上网"
                ),
                Locale::EnUs => format!(
                    "Concurrency test triggered {primary_interruptions} primary network interruption(s); marked adapter Unstable to protect connectivity"
                ),
            },
        };
    }

    if !valid_ip || !step7_ok {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: WifiSelfTestGrade::Failed.as_str().into(),
            primary_interruptions,
            summary: tr(
                "虚拟网卡建组后地址或端口校验未通过，建议优先使用同局域网连接",
                "Virtual adapter IP or port check failed after hosting; prefer using the same LAN",
            )
            .into(),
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
            summary: tr(
                "已完成已认证手机并发直连闭环且主网零中断，并发能力已晋升为 Verified",
                "Completed concurrent direct test with an authenticated phone and zero primary interruptions; promoted to Verified",
            )
            .into(),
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
                summary: tr(
                    "本机并发建组与主网保持正常，保留此前已认证手机闭环的 Verified 等级",
                    "Local concurrent hosting and primary network passed; kept existing Verified grade",
                )
                .into(),
            }
        } else {
            WifiSelfTestReport {
                phase: WifiSelfTestPhase::Completed,
                stage: 2,
                steps,
                verification_grade: WifiSelfTestGrade::LocalGoVerified.as_str().into(),
                primary_interruptions: 0,
                summary: tr(
                    "本机并发建组与主网保持就绪（LocalGoVerified）；需与已认证手机完成一次真实直连后晋升 Verified",
                    "Local concurrent hosting ready (LocalGoVerified); complete one real direct session with an authenticated phone to reach Verified",
                )
                .into(),
            }
        }
    }
}

fn stage2_title(index: u8) -> &'static str {
    match index {
        1 => tr("采集主网络基线快照", "Capture primary network baseline"),
        2 => tr(
            "复核 Wi-Fi Direct 服务与热点冲突",
            "Check Wi-Fi Direct & hotspot conflicts",
        ),
        3 => tr("创建临时虚拟网卡 Autonomous GO", "Create temporary Autonomous GO"),
        4 => tr("校验虚拟网卡私网 IPv4 与实测信道", "Verify virtual IPv4 and channel"),
        5 => tr("复核主 Wi-Fi 关联保持状态", "Verify primary Wi-Fi stability"),
        6 => tr("复核默认路由与原网出口保持", "Verify default route preservation"),
        7 => tr(
            "校验本地 KCP 监听端口绑定与防火墙状态",
            "Verify local KCP UDP bind & firewall",
        ),
        8 => tr(
            "已认证在线手机直连握手探测（可选）",
            "Authenticated phone direct handshake (optional)",
        ),
        9 => tr(
            "小样本往返与投屏稳定性探测（可选）",
            "Sample RTT & mirroring stability (optional)",
        ),
        _ => tr(
            "清理临时虚拟接口与配置复核",
            "Clean up virtual interface & verify",
        ),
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
            tr("用户已取消自检", "Cancelled by user"),
        ));
    }
    WifiSelfTestReport {
        phase: WifiSelfTestPhase::Cancelled,
        stage: 2,
        steps,
        verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
        primary_interruptions,
        summary: tr(
            "阶段 2 自检已取消，临时虚拟接口已清理",
            "Stage 2 self-test cancelled and virtual interface cleaned up",
        )
        .into(),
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
