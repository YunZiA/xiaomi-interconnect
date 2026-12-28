//! 两阶段无线网卡并发直连兼容性自检引擎。
//!
//! - 阶段 1（7 步，[`stage1_static`]）：纯静态与环境只读检测，零断网风险，可自动执行；
//! - 阶段 2（10 步，[`stage2_live_go`]）：受控并发实测，仅由用户显式触发，全程由
//!   `NetworkProtectionGuard` 护航、随时可取消、结束后强制清理临时虚拟接口；
//! - 严格等级区分：无已认证手机完成对端直连闭环时最高仅评定 `local_go_verified`，
//!   只有已认证手机闭环成功且主网中断次数为 0 才晋升 `verified`。

mod stage1_static;
mod stage2_live_go;

use super::Runtime;
use crate::application_events::Domain;
use crate::host::device_profile::{
    SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport, WifiSelfTestStep,
};
use crate::host::lock_policy::LatchMutex;
use crate::i18n::tr;
use interconnect_core::driver_api::StopToken;
use std::sync::Arc;

pub(crate) use stage2_live_go::run_stage2_controlled_probe;

/// 运行时持有的无线网卡两阶段自检状态管理器（单锁维护代次、取消令牌与报告，消除取消竞态）。
#[derive(Default)]
pub(crate) struct WifiSelfTestManager {
    state: LatchMutex<WifiSelfTestState>,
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
        self.state.with(|state| state.report.clone())
    }

    /// 取消正在执行的自检，递增任务代次防止旧线程写回覆盖，返回最新报告。
    pub(crate) fn cancel(&self) -> WifiSelfTestReport {
        self.state.with(|state| {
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
        })
    }

    pub(super) fn begin(&self, stage: u8, phase: WifiSelfTestPhase) -> (u64, StopToken) {
        let stop = StopToken::default();
        self.state.with(|state| {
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
        })
    }

    pub(super) fn finish(&self, generation: u64, next: WifiSelfTestReport) -> WifiSelfTestReport {
        self.state.with(|state| {
            if state.generation != generation {
                // 过期任务绝不覆盖新代次报告，也不得清空新任务的取消令牌。
                return state.report.clone();
            }
            state.active_stop = None;
            state.report = next.clone();
            next
        })
    }
}

pub(super) fn step(
    index: u8,
    title: &str,
    status: SelfTestStepStatus,
    detail: impl Into<String>,
) -> WifiSelfTestStep {
    WifiSelfTestStep {
        index,
        title: title.to_owned(),
        status,
        detail: detail.into(),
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
}

#[cfg(test)]
mod tests;
