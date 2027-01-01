//! 无线网卡兼容性自检阶段 1：7 步纯静态与环境只读检测（零断网风险）。

use super::step;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport,
};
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
            .unwrap_or(tr!(wifi::unknown));
        steps.push(step(
            1,
            tr!(wifi::wifi_hardware_and_driver_info),
            SelfTestStepStatus::Passed,
            tr!(
                wifi::driver_info,
                vendor = caps.vendor.display_name(),
                bus = caps.bus_type.display_name(),
                driver = driver_ver,
            ),
        ));

        // 2. 系统 Wi-Fi Direct 后端就绪态
        let status = self.p2p_driver.status();
        let (s2_status, s2_detail) = match &status {
            P2pStatus::Ready {
                backend, interface, ..
            } => (
                SelfTestStepStatus::Passed,
                tr!(
                    wifi::backend_ready,
                    backend = backend.as_str(),
                    interface = interface
                ),
            ),
            P2pStatus::Unsupported { reason } => (
                SelfTestStepStatus::Warning,
                tr!(wifi::backend_unsupported, reason),
            ),
            P2pStatus::Failed { error } => (
                SelfTestStepStatus::Failed,
                tr!(wifi::backend_probe_failed, error),
            ),
        };
        steps.push(step(
            2,
            tr!(wifi::system_wifi_direct_backend_status),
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
            tr!(wifi::driver_capabilities),
            s3_status,
            tr!(
                wifi::concurrency_caps,
                sta_go = caps.sta_go.as_str(),
                sta_gc = caps.sta_gc.as_str(),
                same_channel = caps.same_channel.as_str(),
                multi_channel = caps.multi_channel.as_str(),
            ),
        ));

        // 4. 当前主 Wi-Fi 频段、信道与默认路由基线
        let wifi = self.p2p_policy.local_wifi_info();
        let snap = self.p2p_policy.driver().snapshot_primary_network();
        let dfs_note =
            if wifi.frequency_mhz > 0 && WifiBand::is_dfs_frequency_mhz(wifi.frequency_mhz) {
                tr!(wifi::dfs_warning)
            } else {
                ""
            };
        let route_note = match snap.as_ref().and_then(|s| s.default_route.as_ref()) {
            Some(_) => tr!(wifi::default_route_ok),
            None => tr!(wifi::no_default_route_observed),
        };
        let s4_status = match wifi.state {
            WifiConnectionState::Connected => SelfTestStepStatus::Passed,
            WifiConnectionState::Disconnected => SelfTestStepStatus::Passed,
            WifiConnectionState::Unknown => SelfTestStepStatus::Warning,
        };
        steps.push(step(
            4,
            tr!(wifi::wifi_route),
            s4_status,
            tr!(
                wifi::wifi_state,
                state = wifi.state,
                frequency = wifi.frequency_mhz,
                dfs = dfs_note,
                route = route_note,
            ),
        ));

        // 5. 移动热点与 192.168.137.0/24 子网冲突预检
        let interfaces = self.sdk_host.local_interfaces();
        let has_conflict = has_non_virtual_192_168_137_conflict(&interfaces);
        steps.push(step(
            5,
            tr!(wifi::mobile_hotspot_subnet_conflict_check),
            if has_conflict {
                SelfTestStepStatus::Warning
            } else {
                SelfTestStepStatus::Passed
            },
            if has_conflict {
                tr!(wifi::address_conflict)
            } else {
                tr!(wifi::no_address_conflict)
            },
        ));

        // 6. 系统防火墙入站放行检查（含 Windows Public Profile）
        let (s6_status, s6_detail) = if !firewall.supported {
            (
                SelfTestStepStatus::Passed,
                tr!(wifi::firewall_not_required).to_owned(),
            )
        } else if !firewall.probe_ok {
            (
                SelfTestStepStatus::Warning,
                tr!(wifi::firewall_probe_incomplete).to_owned(),
            )
        } else if firewall.needs_remediation() {
            (
                SelfTestStepStatus::Warning,
                tr!(
                    wifi::firewall_warning,
                    private_allowed = firewall.private_allowed,
                    public_allowed = firewall.public_allowed,
                ),
            )
        } else {
            (
                SelfTestStepStatus::Passed,
                tr!(wifi::firewall_allowed).to_owned(),
            )
        };
        steps.push(step(
            6,
            tr!(wifi::system_firewall_inbound_check),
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
            tr!(wifi::history_and_rules),
            SelfTestStepStatus::Passed,
            tr!(
                wifi::history_summary,
                grade = grade.as_str(),
                interruptions = interruptions,
                matched = if rule_matched {
                    tr!(wifi::rule_matched)
                } else {
                    tr!(wifi::none)
                },
            ),
        ));

        if stop.is_stopped() {
            return WifiSelfTestReport {
                phase: WifiSelfTestPhase::Cancelled,
                stage: 1,
                steps,
                verification_grade: WifiSelfTestGrade::Cancelled.as_str().into(),
                primary_interruptions: interruptions,
                summary: tr!(wifi::stage_1_static_check_cancelled).into(),
            };
        }

        WifiSelfTestReport {
            phase: WifiSelfTestPhase::Stage1Ready,
            stage: 1,
            steps,
            verification_grade: grade.as_str().into(),
            primary_interruptions: interruptions,
            summary: tr!(wifi::static_checks_complete).into(),
        }
    }
}
