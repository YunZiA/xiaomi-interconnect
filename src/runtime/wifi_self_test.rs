//! 两阶段无线网卡并发直连兼容性自检引擎。
//!
//! - 阶段 1（7 步）：纯静态与环境只读检测，零断网风险，可自动执行；
//! - 阶段 2（10 步）：受控并发实测，仅由用户显式触发，全程由 `NetworkProtectionGuard` 护航、
//!   随时可取消、结束后强制清理临时虚拟接口；
//! - 严格等级区分：无已认证手机完成对端直连闭环时最高仅评定 `local_go_verified`，
//!   只有已认证手机闭环成功且主网中断次数为 0 才晋升 `verified`。

use super::Runtime;
use crate::application_events::Domain;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
};
use crate::i18n::{current_locale, tr, Locale};
use interconnect_core::driver_api::{
    wifi_p2p::{
        AdapterVerificationLevel, CapabilityState, NetworkAnomaly, P2pAction, P2pHostConfig,
        P2pPrimaryNetworkError, P2pStatus, WifiBand, WifiConnectionState, WifiDirectMode,
        WifiP2pDriver,
    },
    StopToken,
};
use interconnect_core::sdk::{
    host_adapter::HostAdapter,
    protocol::p2p::{builtin_compatibility_rules, evaluate_compatibility_rules, ProtectionVerdict},
    P2pPolicy, P2pPreference,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};

/// 运行时持有的无线网卡两阶段自检状态管理器（单锁维护代次、取消令牌与报告，消除取消竞态）。
#[derive(Default)]
pub(crate) struct WifiSelfTestManager {
    state: Mutex<WifiSelfTestState>,
}

#[derive(Default)]
struct WifiSelfTestState {
    generation: u64,
    active_stop: Option<StopToken>,
    report: WifiSelfTestReport,
}

impl WifiSelfTestManager {
    /// 读取当前最新的脱敏自检报告快照。
    pub(crate) fn report(&self) -> WifiSelfTestReport {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .report
            .clone()
    }

    /// 取消正在执行的自检，递增任务代次防止旧线程写回覆盖，返回最新报告。
    pub(crate) fn cancel(&self) -> WifiSelfTestReport {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1);
        if let Some(stop) = state.active_stop.take() {
            stop.request_stop();
        }
        if matches!(
            state.report.phase,
            WifiSelfTestPhase::RunningStage1 | WifiSelfTestPhase::RunningStage2
        ) {
            for step in &mut state.report.steps {
                if matches!(
                    step.status,
                    SelfTestStepStatus::Pending | SelfTestStepStatus::Running
                ) {
                    step.status = SelfTestStepStatus::Skipped;
                    if step.detail.is_empty() {
                        step.detail = tr("用户已取消自检", "Cancelled by user").into();
                    }
                }
            }
            state.report.phase = WifiSelfTestPhase::Cancelled;
            state.report.verification_grade = WifiSelfTestGrade::Cancelled.as_str().into();
            state.report.summary = tr(
                "已取消无线网卡自检，临时资源已清理",
                "Wi-Fi self-test cancelled and temporary resources cleaned up",
            )
            .into();
        }
        state.report.clone()
    }

    fn begin(&self, stage: u8, phase: WifiSelfTestPhase) -> (u64, StopToken) {
        let stop = StopToken::default();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.generation = state.generation.wrapping_add(1);
        if let Some(prev) = state.active_stop.replace(stop.clone()) {
            prev.request_stop();
        }
        state.report = WifiSelfTestReport {
            phase,
            stage,
            steps: Vec::new(),
            verification_grade: WifiSelfTestGrade::Unverified.as_str().into(),
            primary_interruptions: 0,
            summary: if stage == 1 {
                tr(
                    "正在执行阶段 1 基础静态与环境检测…",
                    "Running Stage 1 static and environment checks…",
                )
                .into()
            } else {
                tr(
                    "正在执行阶段 2 受控并发建组实测…",
                    "Running Stage 2 controlled concurrency test…",
                )
                .into()
            },
        };
        (state.generation, stop)
    }

    fn finish(&self, generation: u64, next: WifiSelfTestReport) -> WifiSelfTestReport {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation != generation {
            // 过期任务绝不覆盖新代次报告，也不得清空新任务的取消令牌。
            return state.report.clone();
        }
        state.active_stop = None;
        state.report = next.clone();
        next
    }
}

fn step(index: u8, title: &str, status: SelfTestStepStatus, detail: impl Into<String>) -> WifiSelfTestStep {
    WifiSelfTestStep {
        index,
        title: title.to_owned(),
        status,
        detail: detail.into(),
    }
}

fn has_non_virtual_192_168_137_conflict(
    interfaces: &[interconnect_core::sdk::host_adapter::LocalInterfaceInfo],
) -> bool {
    interfaces.iter().any(|iface| {
        let octets = iface.address.octets();
        let in_ics_subnet = octets[0] == 192 && octets[1] == 168 && octets[2] == 137;
        let name_lower = iface.name.to_ascii_lowercase();
        let is_virtual_direct = name_lower.contains("wi-fi direct")
            || name_lower.contains("wifi direct")
            || name_lower.contains("p2p");
        iface.running && in_ics_subnet && !is_virtual_direct
    })
}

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

fn run_stage2_controlled_probe_with_binder(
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
                    if snap.default_route.is_some() { "存在" } else { "无" }
                ),
                Locale::EnUs => format!(
                    "Primary {}, associated={}, default route={}",
                    snap.interface.0,
                    if snap.connected { "yes" } else { "no" },
                    if snap.default_route.is_some() { "present" } else { "none" }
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
            tr("仅局域网模式下跳过虚拟网卡实测", "Skipped in LAN Only mode"),
            tr(
                "当前处于「仅使用局域网」模式，已跳过虚拟网卡建组实测；如需验证并发直连能力，请先切换为智能连接模式",
                "Currently in LAN Only mode; skipped virtual adapter test. Switch to Smart Connection to test concurrency.",
            ),
        );
    }

    let caps = policy.effective_concurrency_capabilities();
    let can_host_go = driver.capabilities().host_autonomous_go
        && caps.sta_go.is_usable_for_concurrent();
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
                tr("前置并发建组能力不满足，跳过", "Skipped: prerequisite concurrency capability unavailable"),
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
            tr("直连模式已切换为仅局域网，跳过虚拟建组", "Switched to LAN Only; skipped virtual group"),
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
                    Locale::EnUs => format!("Virtual interface {} hosted group successfully", group.interface.0),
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
                    tr("建组期间直连许可已撤销，已跳过虚拟网卡建组", "Direct permission revoked during hosting; skipped"),
                ));
                return permission_revoked_stage2(
                    steps,
                    tr("直连许可已撤销，跳过后续探测", "Direct permission revoked; skipped remaining steps"),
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
                    tr("虚拟建组未成功，跳过后续步骤", "Skipped: virtual group hosting failed"),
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
                tr("主 Wi-Fi 关联状态保持稳定，零中断", "Primary Wi-Fi remained stable with zero interruptions"),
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
                    tr("直连许可已撤销，跳过后续探测", "Direct permission revoked; skipped remaining steps"),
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
                    Locale::ZhCn => format!("建组期间触发主网络异常（{anomaly:?}），已记录 Unstable 熔断"),
                    Locale::EnUs => format!("Primary network anomaly ({anomaly:?}) during hosting; marked Unstable"),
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
            tr("原默认路由出口未被 P2P 虚拟接口抢占", "Default route was not hijacked by the P2P interface"),
        ));
    } else {
        main_healthy = false;
        primary_interruptions = primary_interruptions.saturating_add(1);
        policy.record_concurrent_session_unstable(
            P2pAction::HostAutonomousGo,
            interconnect_core::driver_api::wifi_p2p::NetworkAnomaly::DefaultRouteHijacked,
        );
        steps.push(step(
            6,
            stage2_title(6),
            SelfTestStepStatus::Failed,
            tr("检测到默认路由出口变化，已立即中止并释放虚拟接口", "Default route changed; aborted and released virtual interface"),
        ));
    }

    // 7. 本地 KCP UDP 监听端口绑定与防火墙状态校验（必须真实绑定虚拟网卡地址，严禁回退回环地址）
    let bind_result = if valid_ip {
        udp_binder(local_go_addr)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            tr("虚拟网卡未获取有效私网 IPv4 地址", "Virtual adapter did not obtain a valid private IPv4 address"),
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
        steps.push(step(7, stage2_title(7), SelfTestStepStatus::Failed, err_detail));
    }

    // 8 & 9. 可选已认证手机闭环与稳定性探测
    let phone_verified = match authenticated_peer_probe {
        Some(true) if valid_ip && main_healthy && step7_ok => {
            steps.push(step(
                8,
                stage2_title(8),
                SelfTestStepStatus::Passed,
                tr("已认证手机完成直连握手闭环", "Authenticated phone completed direct handshake"),
            ));
            steps.push(step(
                9,
                stage2_title(9),
                SelfTestStepStatus::Passed,
                tr("小样本往返时延正常，主网零中断", "Sample RTT healthy with zero primary interruptions"),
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
                tr("前置对端握手未完成，跳过稳定性探测", "Skipped: peer handshake did not complete"),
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
        } if !mark_unstable || anomaly == NetworkAnomaly::PermissionRevoked || !anomaly.marks_adapter_unstable() =>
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
                tr("临时虚拟接口与守卫已彻底释放，主网正常", "Virtual interface and guard released; primary network healthy"),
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
        2 => tr("复核 Wi-Fi Direct 服务与热点冲突", "Check Wi-Fi Direct & hotspot conflicts"),
        3 => tr("创建临时虚拟网卡 Autonomous GO", "Create temporary Autonomous GO"),
        4 => tr("校验虚拟网卡私网 IPv4 与实测信道", "Verify virtual IPv4 and channel"),
        5 => tr("复核主 Wi-Fi 关联保持状态", "Verify primary Wi-Fi stability"),
        6 => tr("复核默认路由与原网出口保持", "Verify default route preservation"),
        7 => tr("校验本地 KCP 监听端口绑定与防火墙状态", "Verify local KCP UDP bind & firewall"),
        8 => tr("已认证在线手机直连握手探测（可选）", "Authenticated phone direct handshake (optional)"),
        9 => tr("小样本往返与投屏稳定性探测（可选）", "Sample RTT & mirroring stability (optional)"),
        _ => tr("清理临时虚拟接口与配置复核", "Clean up virtual interface & verify"),
    }
}

fn cancelled_stage2(mut steps: Vec<WifiSelfTestStep>, primary_interruptions: u32) -> WifiSelfTestReport {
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
        steps.push(step(idx, stage2_title(idx), SelfTestStepStatus::Skipped, skip_detail));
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

impl Runtime {
    /// 读取当前无线网卡两阶段兼容性自检报告快照。
    pub(crate) fn wifi_self_test_report(&self) -> WifiSelfTestReport {
        self.wifi_self_test.report()
    }

    /// 取消当前正在进行的无线网卡兼容性自检并通知界面刷新。
    pub(crate) fn cancel_wifi_self_test(&self) -> WifiSelfTestReport {
        let report = self.wifi_self_test.cancel();
        self.changes.notify(Domain::Device);
        report
    }

    /// 执行无线网卡两阶段兼容性自检：
    /// - `include_stage2 = false`：仅运行阶段 1（7 步静态与环境零风险检测）；
    /// - `include_stage2 = true`：执行阶段 2（10 步受控并发实测，含主网保护与自动清理）。
    pub(crate) fn run_wifi_self_test(
        self: &Arc<Self>,
        include_stage2: bool,
    ) -> anyhow::Result<WifiSelfTestReport> {
        let (generation, stop) = self.wifi_self_test.begin(
            if include_stage2 { 2 } else { 1 },
            if include_stage2 {
                WifiSelfTestPhase::RunningStage2
            } else {
                WifiSelfTestPhase::RunningStage1
            },
        );
        self.changes.notify(Domain::Device);

        let firewall = crate::platform::firewall::inspect_current_exe_firewall();
        let report = if !include_stage2 {
            self.run_stage1_static_checks(&firewall, &stop)
        } else {
            // 本机自检不主动向在线手机发送业务请求以免触发手机弹窗，固定传 None；
            // 若该网卡此前已通过真实并发会话晋升 Verified 则保留该等级，否则严格封顶 LocalGoVerified。
            run_stage2_controlled_probe(
                self.p2p_policy.driver(),
                &self.p2p_policy,
                &firewall,
                None,
                &stop,
            )
        };

        let saved = self.wifi_self_test.finish(generation, report);
        self.changes.notify(Domain::Device);
        Ok(saved)
    }

    fn run_stage1_static_checks(
        &self,
        firewall: &crate::platform::firewall::FirewallProfileSnapshot,
        stop: &StopToken,
    ) -> WifiSelfTestReport {
        let mut steps = Vec::with_capacity(7);
        self.p2p_driver.invalidate_probe_cache();

        // 1. 无线网卡硬件与驱动信息
        let caps = self.p2p_policy.effective_concurrency_capabilities();
        let driver_ver = caps
            .driver_version
            .as_deref()
            .filter(|v| !v.is_empty())
            .unwrap_or(tr("未知版本", "Unknown"));
        steps.push(step(
            1,
            tr("无线网卡硬件与驱动信息", "Wi-Fi hardware and driver info"),
            SelfTestStepStatus::Passed,
            match current_locale() {
                Locale::ZhCn => format!(
                    "厂商：{} · 总线：{} · 驱动：{}",
                    caps.vendor.display_name(),
                    caps.bus_type.display_name(),
                    driver_ver
                ),
                Locale::EnUs => format!(
                    "Vendor: {} · Bus: {} · Driver: {}",
                    caps.vendor.display_name(),
                    caps.bus_type.display_name(),
                    driver_ver
                ),
            },
        ));

        // 2. 系统 Wi-Fi Direct 后端就绪态
        let status = self.p2p_driver.status();
        let (s2_status, s2_detail) = match &status {
            P2pStatus::Ready { backend, interface, .. } => (
                SelfTestStepStatus::Passed,
                match current_locale() {
                    Locale::ZhCn => format!("后端 {} 就绪（接口：{}）", backend.as_str(), interface),
                    Locale::EnUs => format!("Backend {} ready (interface: {})", backend.as_str(), interface),
                },
            ),
            P2pStatus::Unsupported { reason } => (
                SelfTestStepStatus::Warning,
                match current_locale() {
                    Locale::ZhCn => format!("当前环境不支持直连后端：{reason}"),
                    Locale::EnUs => format!("Direct backend unsupported: {reason}"),
                },
            ),
            P2pStatus::Failed { error } => (
                SelfTestStepStatus::Failed,
                match current_locale() {
                    Locale::ZhCn => format!("直连后端探测失败：{error}"),
                    Locale::EnUs => format!("Direct backend probe failed: {error}"),
                },
            ),
        };
        steps.push(step(
            2,
            tr("系统 Wi-Fi Direct 后端就绪态", "System Wi-Fi Direct backend status"),
            s2_status,
            s2_detail,
        ));

        // 3. 驱动声明的并发与虚拟接口能力
        let s3_status = if caps.sta_go.is_usable_for_concurrent()
            || caps.sta_gc.is_usable_for_concurrent()
        {
            SelfTestStepStatus::Passed
        } else if caps.sta_go == CapabilityState::Unstable
            || caps.sta_gc == CapabilityState::Unstable
        {
            SelfTestStepStatus::Warning
        } else {
            SelfTestStepStatus::Warning
        };
        steps.push(step(
            3,
            tr("驱动并发与虚拟接口能力", "Driver concurrency & virtual interface capabilities"),
            s3_status,
            match current_locale() {
                Locale::ZhCn => format!(
                    "STA+GO={} · STA+GC={} · 同信道={} · 跨信道={}",
                    caps.sta_go.as_str(),
                    caps.sta_gc.as_str(),
                    caps.same_channel.as_str(),
                    caps.multi_channel.as_str()
                ),
                Locale::EnUs => format!(
                    "STA+GO={} · STA+GC={} · Same-Ch={} · Multi-Ch={}",
                    caps.sta_go.as_str(),
                    caps.sta_gc.as_str(),
                    caps.same_channel.as_str(),
                    caps.multi_channel.as_str()
                ),
            },
        ));

        // 4. 当前主 Wi-Fi 频段、信道与默认路由基线
        let wifi = self.p2p_policy.local_wifi_info();
        let snap = self.p2p_policy.driver().snapshot_primary_network();
        let dfs_note = if wifi.frequency_mhz > 0 && WifiBand::is_dfs_frequency_mhz(wifi.frequency_mhz) {
            tr(
                "（DFS 雷达信道，建组可能切换信道）",
                " (DFS radar channel; hosting may switch channel)",
            )
        } else {
            ""
        };
        let route_note = match snap.as_ref().and_then(|s| s.default_route.as_ref()) {
            Some(_) => tr("默认路由正常", "Default route OK"),
            None => tr("未观测到默认路由", "No default route observed"),
        };
        let s4_status = match wifi.state {
            WifiConnectionState::Connected => SelfTestStepStatus::Passed,
            WifiConnectionState::Disconnected => SelfTestStepStatus::Passed,
            WifiConnectionState::Unknown => SelfTestStepStatus::Warning,
        };
        steps.push(step(
            4,
            tr("主 Wi-Fi 频段、信道与路由基线", "Primary Wi-Fi band, channel & route baseline"),
            s4_status,
            match current_locale() {
                Locale::ZhCn => format!(
                    "状态={:?} · 频率={} MHz{} · {}",
                    wifi.state, wifi.frequency_mhz, dfs_note, route_note
                ),
                Locale::EnUs => format!(
                    "State={:?} · Freq={} MHz{} · {}",
                    wifi.state, wifi.frequency_mhz, dfs_note, route_note
                ),
            },
        ));

        // 5. 移动热点与 192.168.137.0/24 子网冲突预检
        let interfaces = self.sdk_host.local_interfaces();
        let has_conflict = has_non_virtual_192_168_137_conflict(&interfaces);
        steps.push(step(
            5,
            tr("移动热点与子网冲突预检", "Mobile hotspot & subnet conflict check"),
            if has_conflict {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            if has_conflict {
                tr(
                    "检测到非虚拟网卡占用 192.168.137.0/24 网段（可能与移动热点/ICS/Hyper-V 冲突）",
                    "Detected non-virtual interface on 192.168.137.0/24 (may conflict with Mobile Hotspot/ICS/Hyper-V)",
                )
            } else {
                tr(
                    "未发现 192.168.137.0/24 子网冲突",
                    "No 192.168.137.0/24 subnet conflict detected",
                )
            },
        ));

        // 6. 系统防火墙入站放行检查（含 Windows Public Profile）
        let (s6_status, s6_detail) = if !firewall.supported {
            (
                SelfTestStepStatus::Passed,
                tr(
                    "当前操作系统无需 Windows 防火墙公用网络放行配置",
                    "Windows Public Firewall configuration is not required on this OS",
                )
                .to_owned(),
            )
        } else if !firewall.probe_ok {
            (
                SelfTestStepStatus::Warning,
                tr(
                    "防火墙探测未完成，请确认已放行本程序入站",
                    "Firewall probe incomplete; please ensure inbound access is allowed",
                )
                .to_owned(),
            )
        } else if firewall.needs_remediation() {
            (
                SelfTestStepStatus::Warning,
                match current_locale() {
                    Locale::ZhCn => format!(
                        "防火墙未完整放行（专用={}，公用={}），虚拟直连网卡常归入公用网络，建议一键放行",
                        firewall.private_allowed, firewall.public_allowed
                    ),
                    Locale::EnUs => format!(
                        "Firewall not fully allowed (Private={}, Public={}); virtual direct adapters often use Public profile",
                        firewall.private_allowed, firewall.public_allowed
                    ),
                },
            )
        } else {
            (
                SelfTestStepStatus::Passed,
                tr(
                    "系统防火墙专用与公用网络均已放行本程序入站",
                    "Inbound access allowed for both Private and Public firewall profiles",
                )
                .to_owned(),
            )
        };
        steps.push(step(
            6,
            tr("系统防火墙入站放行检查", "System firewall inbound check"),
            s6_status,
            s6_detail,
        ));

        // 7. 本机历史兼容性记录与命中规则
        let records = self.sdk_host.load_wifi_compatibility_records();
        let matched = evaluate_compatibility_rules(&caps, builtin_compatibility_rules());
        let existing_record = records
            .iter()
            .find(|r| !caps.adapter_fingerprint.is_empty() && r.adapter_fingerprint == caps.adapter_fingerprint);
        let grade = existing_record.map_or(WifiSelfTestGrade::Stage1Ready, |rec| {
            match rec.verification_level {
                AdapterVerificationLevel::Verified => WifiSelfTestGrade::Verified,
                AdapterVerificationLevel::LocalGoVerified => WifiSelfTestGrade::LocalGoVerified,
                AdapterVerificationLevel::None => WifiSelfTestGrade::Stage1Ready,
            }
        });
        let interruptions = existing_record.map_or(0, |r| r.primary_interruptions);
        let rule_matched = matched.disable_concurrent_go
            || matched.disable_concurrent_gc
            || matched.disable_mcc
            || matched.prefer_same_channel
            || matched.readiness_timeout.is_some()
            || matched.max_airtime_ratio_pct.is_some();
        steps.push(step(
            7,
            tr("兼容性规则与本机历史验证记录", "Compatibility rules & local verification history"),
            SelfTestStepStatus::Passed,
            match current_locale() {
                Locale::ZhCn => format!(
                    "历史等级={} · 主网中断累计={} · 命中修正规则={}",
                    grade.as_str(),
                    interruptions,
                    if rule_matched { "是" } else { "无" }
                ),
                Locale::EnUs => format!(
                    "History grade={} · Total interruptions={} · Rule matched={}",
                    grade.as_str(),
                    interruptions,
                    if rule_matched { "yes" } else { "none" }
                ),
            },
        ));

        if stop.is_stopped() {
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Cancelled,
                stage: 1,
                steps,
                verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
                primary_interruptions: interruptions,
                summary: tr("阶段 1 静态检测已取消", "Stage 1 static check cancelled").into(),
            };
        }

        WifiSelfTestReport {
            phase: WifiSelfTestPhase::Stage1Ready,
            stage: 1,
            steps,
            verification_grade: grade.as_str().into(),
            primary_interruptions: interruptions,
            summary: tr(
                "阶段 1 基础静态与环境检测完成（零断网风险）；可点击执行阶段 2 受控并发实测",
                "Stage 1 static & environment checks completed (zero disconnect risk); ready for Stage 2 controlled concurrency test",
            )
            .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::firewall::FirewallProfileSnapshot;
    use interconnect_core::driver_api::wifi_p2p::{
        ConnectivityState, NetworkInterfaceId, P2pAssociation, P2pCapabilities, P2pHostedGroup,
        P2pJoinConfig, P2pJoinGuard, PrimaryNetworkSnapshot, RouteInfo, WifiBusType,
        WifiConcurrencyCapabilities, WifiInterfaceInfo, WifiVendor,
    };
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        assert!(guard_dropped.load(Ordering::Acquire), "临时虚拟接口守卫必须释放");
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        let policy = P2pPolicy::new(driver.clone(), interconnect_core::sdk::P2pPreference::Auto);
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
        use interconnect_core::driver_api::wifi_p2p::{
            P2pAssociation, P2pCapabilities, P2pHostedGroup, P2pJoinConfig, P2pJoinGuard,
            WifiConcurrencyCapabilities,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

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
            fn local_wifi_info(&self) -> Option<interconnect_core::driver_api::wifi_p2p::WifiInterfaceInfo> {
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
                    interface: interconnect_core::driver_api::wifi_p2p::NetworkInterfaceId(
                        "p2p-virt0".into(),
                    ),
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
            fn local_interfaces(&self) -> Vec<interconnect_core::sdk::host_adapter::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> interconnect_core::sdk::host_adapter::LocalNetworkIdentity {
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
        use interconnect_core::driver_api::wifi_p2p::{
            ConnectivityState, NetworkInterfaceId, P2pAssociation, P2pCapabilities,
            P2pHostedGroup, P2pJoinConfig, P2pJoinGuard, PrimaryNetworkSnapshot, RouteInfo,
            WifiConcurrencyCapabilities,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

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
            fn local_interfaces(&self) -> Vec<interconnect_core::sdk::host_adapter::LocalInterfaceInfo> {
                Vec::new()
            }
            fn local_network_identity(&self) -> interconnect_core::sdk::host_adapter::LocalNetworkIdentity {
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
            fn local_wifi_info(&self) -> Option<interconnect_core::driver_api::wifi_p2p::WifiInterfaceInfo> {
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
        assert!(dropped.load(Ordering::Acquire), "许可撤销后必须立即释放虚拟 GO 守卫");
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
}
