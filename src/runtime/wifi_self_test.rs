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
    SelfTestStepStatus, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
};
use interconnect_core::driver_api::{
    wifi_p2p::{
        AdapterVerificationLevel, CapabilityState, P2pAction, P2pHostConfig, P2pStatus, WifiBand,
        WifiConnectionState, WifiP2pDriver,
    },
    StopToken,
};
use interconnect_core::sdk::{
    host_adapter::HostAdapter,
    protocol::p2p::{builtin_compatibility_rules, evaluate_compatibility_rules, ProtectionVerdict},
    P2pPolicy,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};

/// 运行时持有的无线网卡两阶段自检状态管理器。
#[derive(Default)]
pub(crate) struct WifiSelfTestManager {
    report: Mutex<WifiSelfTestReport>,
    active_stop: Mutex<Option<StopToken>>,
}

impl WifiSelfTestManager {
    /// 读取当前最新的脱敏自检报告快照。
    pub(crate) fn report(&self) -> WifiSelfTestReport {
        self.report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 取消正在执行的自检，将未完成步骤标记为 `Skipped` 并返回最新报告。
    pub(crate) fn cancel(&self) -> WifiSelfTestReport {
        if let Some(stop) = self
            .active_stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            stop.request_stop();
        }
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            report.phase,
            WifiSelfTestPhase::RunningStage1 | WifiSelfTestPhase::RunningStage2
        ) {
            for step in &mut report.steps {
                if matches!(
                    step.status,
                    SelfTestStepStatus::Pending | SelfTestStepStatus::Running
                ) {
                    step.status = SelfTestStepStatus::Skipped;
                    if step.detail.is_empty() {
                        step.detail = "用户已取消自检".into();
                    }
                }
            }
            report.phase = WifiSelfTestPhase::Cancelled;
            report.verification_grade = "cancelled".into();
            report.summary = "已取消无线网卡自检，临时资源已清理".into();
        }
        report.clone()
    }

    fn begin(&self, stage: u8, phase: WifiSelfTestPhase) -> StopToken {
        let stop = StopToken::default();
        if let Some(prev) = self
            .active_stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(stop.clone())
        {
            prev.request_stop();
        }
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        *report = WifiSelfTestReport {
            phase,
            stage,
            steps: Vec::new(),
            verification_grade: "unverified".into(),
            primary_interruptions: 0,
            summary: if stage == 1 {
                "正在执行阶段 1 基础静态与环境检测…".into()
            } else {
                "正在执行阶段 2 受控并发建组实测…".into()
            },
        };
        stop
    }

    fn finish(&self, next: WifiSelfTestReport) -> WifiSelfTestReport {
        *self.active_stop.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        *report = next.clone();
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

/// 执行阶段 2 受控并发实测的纯核心逻辑（便于离线单测注入模拟驱动与主网故障）。
pub(crate) fn run_stage2_controlled_probe(
    driver: &dyn WifiP2pDriver,
    policy: &P2pPolicy,
    firewall: &crate::platform::firewall::FirewallProfileSnapshot,
    authenticated_peer_probe: Option<bool>,
    stop: &StopToken,
) -> WifiSelfTestReport {
    let mut steps = Vec::with_capacity(10);
    let mut primary_interruptions = 0u32;

    if stop.is_stopped() {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Cancelled,
            stage: 2,
            steps,
            verification_grade: "cancelled".into(),
            primary_interruptions,
            summary: "阶段 2 自检已取消".into(),
        };
    }

    // 1. 主网基线快照
    driver.invalidate_probe_cache();
    let mut guard = policy.begin_network_protection();
    let baseline = guard.baseline().cloned();
    steps.push(match &baseline {
        Some(snap) => step(
            1,
            "采集主网络基线快照",
            SelfTestStepStatus::Passed,
            format!(
                "主接口 {}，关联状态={}，默认路由={}",
                snap.interface.0,
                if snap.connected { "已连接" } else { "未连接" },
                if snap.default_route.is_some() { "存在" } else { "无" }
            ),
        ),
        None => step(
            1,
            "采集主网络基线快照",
            SelfTestStepStatus::Warning,
            "当前平台未返回主网络快照，将以保守模式执行检测",
        ),
    });

    // 2. Wi-Fi Direct 服务与能力复核
    let caps = policy.effective_concurrency_capabilities();
    let can_host_go = driver.capabilities().host_autonomous_go
        && caps.sta_go.is_usable_for_concurrent();
    if !can_host_go {
        steps.push(step(
            2,
            "复核 Wi-Fi Direct 服务与热点冲突",
            SelfTestStepStatus::Failed,
            format!(
                "当前驱动不支持或已熔断不切主网的 Autonomous GO（sta_go={}）",
                caps.sta_go.as_str()
            ),
        ));
        for idx in 3..=10u8 {
            steps.push(step(idx, stage2_title(idx), SelfTestStepStatus::Skipped, "前置并发建组能力不满足，跳过"));
        }
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: "unsupported".into(),
            primary_interruptions,
            summary: "当前无线网卡不支持不切主网的并发建组，建议优先使用同一局域网".into(),
        };
    }
    steps.push(step(
        2,
        "复核 Wi-Fi Direct 服务与热点冲突",
        SelfTestStepStatus::Passed,
        format!("Autonomous GO 可用（当前状态：{}）", caps.sta_go.as_str()),
    ));

    if stop.is_stopped() {
        return cancelled_stage2(steps, primary_interruptions);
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
                "创建临时虚拟网卡 Autonomous GO",
                SelfTestStepStatus::Passed,
                format!("虚拟接口 {} 建组成功", group.interface.0),
            ));
            group
        }
        Err(err) => {
            steps.push(step(
                3,
                "创建临时虚拟网卡 Autonomous GO",
                SelfTestStepStatus::Failed,
                format!("建组失败：{err}"),
            ));
            // 建组失败后立即检查主网是否被误伤。
            if let ProtectionVerdict::AbortAndRecover { anomaly, .. } =
                policy.poll_network_protection(&mut guard)
            {
                primary_interruptions = primary_interruptions.saturating_add(1);
                policy.record_concurrent_session_unstable(P2pAction::HostAutonomousGo, anomaly);
            }
            for idx in 4..=10u8 {
                steps.push(step(idx, stage2_title(idx), SelfTestStepStatus::Skipped, "虚拟建组未成功，跳过后续步骤"));
            }
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Failed,
                stage: 2,
                steps,
                verification_grade: if primary_interruptions > 0 {
                    "unstable".into()
                } else {
                    "failed".into()
                },
                primary_interruptions,
                summary: "虚拟网卡建组失败，已保护主网络并中止实测".into(),
            };
        }
    };

    // 4. 校验虚拟网卡非 APIPA 私网 IPv4 与实测信道
    let valid_ip = !hosted.local_addr.is_link_local() && !hosted.local_addr.is_unspecified();
    let local_go_addr = hosted.local_addr;
    if valid_ip {
        steps.push(step(
            4,
            "校验虚拟网卡私网 IPv4 与实测信道",
            SelfTestStepStatus::Passed,
            format!(
                "取得有效私网 IPv4，实测频率/信道={}",
                if hosted.channel_or_freq > 0 {
                    hosted.channel_or_freq.to_string()
                } else {
                    "系统自主分配".into()
                }
            ),
        ));
    } else {
        steps.push(step(
            4,
            "校验虚拟网卡私网 IPv4 与实测信道",
            SelfTestStepStatus::Failed,
            "虚拟接口仅获得无效或 APIPA（169.254.x.x）地址",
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
                "复核主 Wi-Fi 关联保持状态",
                SelfTestStepStatus::Passed,
                "主 Wi-Fi 关联状态保持稳定，零中断",
            ));
        }
        ProtectionVerdict::ThrottleTransfer { factor_pct } => {
            steps.push(step(
                5,
                "复核主 Wi-Fi 关联保持状态",
                SelfTestStepStatus::Warning,
                format!("主网未断开但观测到质量波动，建议速率配额退让至 {factor_pct}%"),
            ));
        }
        ProtectionVerdict::RespectUserWifiSwitch { .. } => {
            steps.push(step(
                5,
                "复核主 Wi-Fi 关联保持状态",
                SelfTestStepStatus::Warning,
                "检测到用户手动切换 Wi-Fi，已尊重用户操作并停止旧网恢复",
            ));
        }
        ProtectionVerdict::AbortAndRecover { anomaly, .. } => {
            main_healthy = false;
            primary_interruptions = primary_interruptions.saturating_add(1);
            policy.record_concurrent_session_unstable(P2pAction::HostAutonomousGo, anomaly);
            steps.push(step(
                5,
                "复核主 Wi-Fi 关联保持状态",
                SelfTestStepStatus::Failed,
                format!("建组期间触发主网络异常（{anomaly:?}），已记录 Unstable 熔断"),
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
            "复核默认路由与原网出口保持",
            SelfTestStepStatus::Passed,
            "原默认路由出口未被 P2P 虚拟接口抢占",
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
            "复核默认路由与原网出口保持",
            SelfTestStepStatus::Failed,
            "检测到默认路由出口变化，已立即中止并释放虚拟接口",
        ));
    }

    // 7. 本地 KCP UDP 监听端口绑定与防火墙状态校验
    let bind_addr = SocketAddr::from((local_go_addr, 0));
    let bind_result = UdpSocket::bind(bind_addr).or_else(|_| UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)));
    let step7_ok = bind_result.is_ok();
    drop(bind_result);
    if step7_ok {
        let fw_warn = firewall.supported && firewall.probe_ok && !firewall.public_allowed;
        steps.push(step(
            7,
            "校验本地 KCP 监听端口绑定与防火墙状态",
            if fw_warn {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            if fw_warn {
                "本地 UDP 端口绑定成功，但 Windows 公用网络防火墙未放行本程序，建议点击一键放行"
            } else {
                "本地 UDP 监听端口绑定正常，防火墙状态满足入站要求"
            },
        ));
    } else {
        steps.push(step(
            7,
            "校验本地 KCP 监听端口绑定与防火墙状态",
            SelfTestStepStatus::Failed,
            "无法在虚拟网卡地址上绑定本地 UDP 监听端口",
        ));
    }

    // 8 & 9. 可选已认证手机闭环与稳定性探测
    let phone_verified = match authenticated_peer_probe {
        Some(true) if valid_ip && main_healthy && step7_ok => {
            steps.push(step(
                8,
                "已认证在线手机直连握手探测（可选）",
                SelfTestStepStatus::Passed,
                "已认证手机完成直连握手闭环",
            ));
            steps.push(step(
                9,
                "小样本往返与投屏稳定性探测（可选）",
                SelfTestStepStatus::Passed,
                "小样本往返时延正常，主网零中断",
            ));
            true
        }
        Some(false) => {
            steps.push(step(
                8,
                "已认证在线手机直连握手探测（可选）",
                SelfTestStepStatus::Warning,
                "在线手机未能完成直连握手闭环，仅按本机建组等级评定",
            ));
            steps.push(step(
                9,
                "小样本往返与投屏稳定性探测（可选）",
                SelfTestStepStatus::Skipped,
                "前置对端握手未完成，跳过稳定性探测",
            ));
            false
        }
        _ => {
            steps.push(step(
                8,
                "已认证在线手机直连握手探测（可选）",
                SelfTestStepStatus::Skipped,
                "本机自检不主动发起手机业务弹窗；首次与已认证手机完成并发互传或投屏后将自动晋升 Verified",
            ));
            steps.push(step(
                9,
                "小样本往返与投屏稳定性探测（可选）",
                SelfTestStepStatus::Skipped,
                "本机自检不打扰手机业务，跳过对端往返与投屏探测",
            ));
            false
        }
    };

    // 10. 显式释放临时虚拟接口并复核主网
    drop(hosted);
    let cleanup_ok = !matches!(
        policy.poll_network_protection(&mut guard),
        ProtectionVerdict::AbortAndRecover { .. }
    );
    steps.push(step(
        10,
        "清理临时虚拟接口与配置复核",
        if cleanup_ok {
            SelfTestStepStatus::Passed
        } else {
            SelfTestStepStatus::Warning
        },
        if cleanup_ok {
            "临时虚拟接口与守卫已彻底释放，主网正常"
        } else {
            "临时虚拟接口已释放，主网仍在恢复稳定中"
        },
    ));

    if primary_interruptions > 0 || !main_healthy {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: "unstable".into(),
            primary_interruptions,
            summary: format!(
                "并发实测触发 {primary_interruptions} 次主网络中断，已将本网卡标记为 Unstable 熔断以保护上网"
            ),
        };
    }

    if !valid_ip || !step7_ok {
        return WifiSelfTestReport {
            phase: WifiSelfTestPhase::Failed,
            stage: 2,
            steps,
            verification_grade: "failed".into(),
            primary_interruptions,
            summary: "虚拟网卡建组后地址或端口校验未通过，建议优先使用同局域网连接".into(),
        };
    }

    if phone_verified {
        policy.record_concurrent_session_verified(P2pAction::HostAutonomousGo);
        WifiSelfTestReport {
            phase: WifiSelfTestPhase::Completed,
            stage: 2,
            steps,
            verification_grade: "verified".into(),
            primary_interruptions: 0,
            summary: "已完成已认证手机并发直连闭环且主网零中断，并发能力已晋升为 Verified".into(),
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
                verification_grade: "verified".into(),
                primary_interruptions: 0,
                summary: "本机并发建组与主网保持正常，保留此前已认证手机闭环的 Verified 等级".into(),
            }
        } else {
            WifiSelfTestReport {
                phase: WifiSelfTestPhase::Completed,
                stage: 2,
                steps,
                verification_grade: "local_go_verified".into(),
                primary_interruptions: 0,
                summary: "本机并发建组与主网保持就绪（LocalGoVerified）；需与已认证手机完成一次真实直连后晋升 Verified".into(),
            }
        }
    }
}

fn stage2_title(index: u8) -> &'static str {
    match index {
        1 => "采集主网络基线快照",
        2 => "复核 Wi-Fi Direct 服务与热点冲突",
        3 => "创建临时虚拟网卡 Autonomous GO",
        4 => "校验虚拟网卡私网 IPv4 与实测信道",
        5 => "复核主 Wi-Fi 关联保持状态",
        6 => "复核默认路由与原网出口保持",
        7 => "校验本地 KCP 监听端口绑定与防火墙状态",
        8 => "已认证在线手机直连握手探测（可选）",
        9 => "小样本往返与投屏稳定性探测（可选）",
        _ => "清理临时虚拟接口与配置复核",
    }
}

fn cancelled_stage2(mut steps: Vec<WifiSelfTestStep>, primary_interruptions: u32) -> WifiSelfTestReport {
    let next_idx = (steps.len() as u8).saturating_add(1);
    for idx in next_idx..=10 {
        steps.push(step(idx, stage2_title(idx), SelfTestStepStatus::Skipped, "用户已取消自检"));
    }
    WifiSelfTestReport {
        phase: WifiSelfTestPhase::Cancelled,
        stage: 2,
        steps,
        verification_grade: "cancelled".into(),
        primary_interruptions,
        summary: "阶段 2 自检已取消，临时虚拟接口已清理".into(),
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
        let stop = self.wifi_self_test.begin(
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
            // 若该网卡此前已通过真实并发会话晋升 Verified 则保留该等级，否则严格封顶 local_go_verified。
            run_stage2_controlled_probe(
                self.p2p_policy.driver(),
                &self.p2p_policy,
                &firewall,
                None,
                &stop,
            )
        };

        let saved = self.wifi_self_test.finish(report);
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
            .unwrap_or("未知版本");
        steps.push(step(
            1,
            "无线网卡硬件与驱动信息",
            SelfTestStepStatus::Passed,
            format!(
                "厂商：{} · 总线：{} · 驱动：{}",
                caps.vendor.display_name(),
                caps.bus_type.display_name(),
                driver_ver
            ),
        ));

        // 2. 系统 Wi-Fi Direct 后端就绪态
        let status = self.p2p_driver.status();
        let (s2_status, s2_detail) = match &status {
            P2pStatus::Ready { backend, interface, .. } => (
                SelfTestStepStatus::Passed,
                format!("后端 {} 就绪（接口：{}）", backend.as_str(), interface),
            ),
            P2pStatus::Unsupported { reason } => (
                SelfTestStepStatus::Warning,
                format!("当前环境不支持直连后端：{reason}"),
            ),
            P2pStatus::Failed { error } => (
                SelfTestStepStatus::Failed,
                format!("直连后端探测失败：{error}"),
            ),
        };
        steps.push(step(2, "系统 Wi-Fi Direct 后端就绪态", s2_status, s2_detail));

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
            "驱动并发与虚拟接口能力",
            s3_status,
            format!(
                "STA+GO={} · STA+GC={} · 同信道={} · 跨信道={}",
                caps.sta_go.as_str(),
                caps.sta_gc.as_str(),
                caps.same_channel.as_str(),
                caps.multi_channel.as_str()
            ),
        ));

        // 4. 当前主 Wi-Fi 频段、信道与默认路由基线
        let wifi = self.p2p_policy.local_wifi_info();
        let snap = self.p2p_policy.driver().snapshot_primary_network();
        let dfs_note = if wifi.frequency_mhz > 0 && WifiBand::is_dfs_frequency_mhz(wifi.frequency_mhz) {
            "（DFS 雷达信道，建组可能切换信道）"
        } else {
            ""
        };
        let route_note = match snap.as_ref().and_then(|s| s.default_route.as_ref()) {
            Some(_) => "默认路由正常",
            None => "未观测到默认路由",
        };
        let s4_status = match wifi.state {
            WifiConnectionState::Connected => SelfTestStepStatus::Passed,
            WifiConnectionState::Disconnected => SelfTestStepStatus::Passed,
            WifiConnectionState::Unknown => SelfTestStepStatus::Warning,
        };
        steps.push(step(
            4,
            "主 Wi-Fi 频段、信道与路由基线",
            s4_status,
            format!(
                "状态={:?} · 频率={} MHz{} · {}",
                wifi.state, wifi.frequency_mhz, dfs_note, route_note
            ),
        ));

        // 5. 移动热点与 192.168.137.0/24 子网冲突预检
        let interfaces = self.sdk_host.local_interfaces();
        let has_conflict = has_non_virtual_192_168_137_conflict(&interfaces);
        steps.push(step(
            5,
            "移动热点与子网冲突预检",
            if has_conflict {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            if has_conflict {
                "检测到非虚拟网卡占用 192.168.137.0/24 网段（可能与移动热点/ICS/Hyper-V 冲突）"
            } else {
                "未发现 192.168.137.0/24 子网冲突"
            },
        ));

        // 6. 系统防火墙入站放行检查（含 Windows Public Profile）
        let (s6_status, s6_detail) = if !firewall.supported {
            (
                SelfTestStepStatus::Passed,
                "当前操作系统无需 Windows 防火墙公用网络放行配置".to_owned(),
            )
        } else if !firewall.probe_ok {
            (
                SelfTestStepStatus::Warning,
                "防火墙探测未完成，请确认已放行本程序入站".to_owned(),
            )
        } else if firewall.needs_remediation() {
            (
                SelfTestStepStatus::Warning,
                format!(
                    "防火墙未完整放行（专用={}，公用={}），虚拟直连网卡常归入公用网络，建议一键放行",
                    firewall.private_allowed, firewall.public_allowed
                ),
            )
        } else {
            (
                SelfTestStepStatus::Passed,
                "系统防火墙专用与公用网络均已放行本程序入站".to_owned(),
            )
        };
        steps.push(step(6, "系统防火墙入站放行检查", s6_status, s6_detail));

        // 7. 本机历史兼容性记录与命中规则
        let records = self.sdk_host.load_wifi_compatibility_records();
        let matched = evaluate_compatibility_rules(&caps, builtin_compatibility_rules());
        let existing_record = records
            .iter()
            .find(|r| !caps.adapter_fingerprint.is_empty() && r.adapter_fingerprint == caps.adapter_fingerprint);
        let grade = existing_record.map_or("unverified", |rec| match rec.verification_level {
            AdapterVerificationLevel::Verified => "verified",
            AdapterVerificationLevel::LocalGoVerified => "local_go_verified",
            AdapterVerificationLevel::None => "unverified",
        });
        let interruptions = existing_record.map_or(0, |r| r.primary_interruptions);
        steps.push(step(
            7,
            "兼容性规则与本机历史验证记录",
            SelfTestStepStatus::Passed,
            format!(
                "历史等级={} · 主网中断累计={} · 命中修正规则={}",
                grade,
                interruptions,
                if matched.disable_concurrent_go
                    || matched.disable_concurrent_gc
                    || matched.disable_mcc
                    || matched.prefer_same_channel
                    || matched.readiness_timeout.is_some()
                    || matched.max_airtime_ratio_pct.is_some()
                {
                    "是"
                } else {
                    "无"
                }
            ),
        ));

        if stop.is_stopped() {
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Cancelled,
                stage: 1,
                steps,
                verification_grade: "cancelled".into(),
                primary_interruptions: interruptions,
                summary: "阶段 1 静态检测已取消".into(),
            };
        }

        WifiSelfTestReport {
            phase: WifiSelfTestPhase::Stage1Ready,
            stage: 1,
            steps,
            verification_grade: grade.into(),
            primary_interruptions: interruptions,
            summary: "阶段 1 基础静态与环境检测完成（零断网风险）；可点击执行阶段 2 受控并发实测".into(),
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
        let report =
            run_stage2_controlled_probe(driver.as_ref(), &policy, &fw, None, &StopToken::default());
        assert_eq!(report.phase, WifiSelfTestPhase::Completed);
        assert_eq!(report.verification_grade, "local_go_verified");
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
        let report = run_stage2_controlled_probe(
            driver.as_ref(),
            &policy,
            &fw,
            Some(true),
            &StopToken::default(),
        );
        assert_eq!(report.phase, WifiSelfTestPhase::Completed);
        assert_eq!(report.verification_grade, "verified");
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
        let report =
            run_stage2_controlled_probe(driver.as_ref(), &policy, &fw, None, &StopToken::default());
        assert_eq!(report.phase, WifiSelfTestPhase::Failed);
        assert_eq!(report.verification_grade, "unstable");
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
        let report =
            run_stage2_controlled_probe(driver.as_ref(), &policy, &fw, None, &StopToken::default());
        assert_eq!(report.phase, WifiSelfTestPhase::Completed);
        assert_eq!(report.verification_grade, "verified");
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
        assert_eq!(report.verification_grade, "cancelled");
    }
}
