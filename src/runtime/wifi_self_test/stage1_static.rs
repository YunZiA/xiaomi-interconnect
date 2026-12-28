//! 无线网卡兼容性自检阶段 1：7 步纯静态与环境只读检测（零断网风险）。

use super::step;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport,
};
use crate::i18n::{current_locale, tr, Locale};
use crate::runtime::Runtime;
use interconnect_core::driver_api::{
    wifi_p2p::{
        AdapterVerificationLevel, CapabilityState, P2pStatus, WifiBand, WifiConnectionState,
        WifiP2pDriver,
    },
    StopToken,
};
use interconnect_core::sdk::{
    host_adapter::HostAdapter,
    protocol::p2p::{builtin_compatibility_rules, evaluate_compatibility_rules},
};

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

impl Runtime {
    pub(super) fn run_stage1_static_checks(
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
            P2pStatus::Ready {
                backend, interface, ..
            } => (
                SelfTestStepStatus::Passed,
                match current_locale() {
                    Locale::ZhCn => {
                        format!("后端 {} 就绪（接口：{}）", backend.as_str(), interface)
                    }
                    Locale::EnUs => {
                        format!("Backend {} ready (interface: {})", backend.as_str(), interface)
                    }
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
            tr(
                "驱动并发与虚拟接口能力",
                "Driver concurrency & virtual interface capabilities",
            ),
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
        let dfs_note =
            if wifi.frequency_mhz > 0 && WifiBand::is_dfs_frequency_mhz(wifi.frequency_mhz) {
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
            tr(
                "主 Wi-Fi 频段、信道与路由基线",
                "Primary Wi-Fi band, channel & route baseline",
            ),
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
        let existing_record = records.iter().find(|r| {
            !caps.adapter_fingerprint.is_empty()
                && r.adapter_fingerprint == caps.adapter_fingerprint
        });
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
            tr(
                "兼容性规则与本机历史验证记录",
                "Compatibility rules & local verification history",
            ),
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
