//! 无线网卡两阶段兼容性自检独立居中弹窗与双入口状态展示。
//!
//! 弹窗覆盖于设置中心之上：首次打开且尚无自检结果时自动执行阶段 1（零断网风险静态检测）；
//! 阶段 2 受控并发实测进行中关闭弹窗或按 Esc 仅收起视图，不中止后台检测与资源清理。

use gpui::{
    div, prelude::*, px, svg, Context, Div, FocusHandle, FontWeight, Hsla, InteractiveElement,
    ParentElement, Role, Stateful, StatefulInteractiveElement, Styled, Window,
};

use super::{ControlCenterModal, WorkspacePage};
use crate::application_api::{
    events::Domain, P2pView, SelfTestStepStatus, WifiSelfTestGrade, WifiSelfTestPhase,
    WifiSelfTestReport,
};
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT,
    RADIUS_CARD_SM, RADIUS_DIALOG,
};
use crate::gpui_app::components::{
    ui_button, ui_icon_button, ui_modal_dialog, ui_popover_backdrop, ui_popover_surface,
    ButtonSize, ButtonVariant, FocusScopeExt, IconButtonExt,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};

/// 无线网卡兼容性自检的统一中英文标题，供「设备互联」与「诊断」双入口与弹窗共享。
pub(super) fn wifi_self_test_title() -> &'static str {
    tr("无线网卡兼容性自检", "Wi-Fi Compatibility Self-Test")
}

/// 控制中心持有的无线网卡兼容性自检弹窗瞬态；自检报告正文仍以 `RuntimeStore` 快照为唯一数据源。
pub(super) struct WifiSelfTestPanel {
    pub(super) open: bool,
    pub(super) running: bool,
    pub(super) running_stage2: bool,
    request_generation: u64,
    pub(super) focus_handle: FocusHandle,
}

impl WifiSelfTestPanel {
    pub(super) fn new(cx: &mut Context<ControlCenterModal>) -> Self {
        Self {
            open: false,
            running: false,
            running_stage2: false,
            request_generation: 0,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl ControlCenterModal {
    pub(super) fn is_wifi_self_test_running(&self, report: &WifiSelfTestReport) -> bool {
        self.is_wifi_self_test_stage1_running(report)
            || self.is_wifi_self_test_stage2_running(report)
    }

    fn is_wifi_self_test_stage1_running(&self, report: &WifiSelfTestReport) -> bool {
        (self.wifi_self_test.running && !self.wifi_self_test.running_stage2)
            || matches!(report.phase, WifiSelfTestPhase::RunningStage1)
    }

    fn is_wifi_self_test_stage2_running(&self, report: &WifiSelfTestReport) -> bool {
        (self.wifi_self_test.running && self.wifi_self_test.running_stage2)
            || matches!(report.phase, WifiSelfTestPhase::RunningStage2)
    }

    #[cfg(all(test, debug_assertions))]
    pub(super) fn is_wifi_self_test_running_for_test(&self) -> bool {
        self.wifi_self_test.running
    }

    /// 呼出无线网卡兼容性自检弹窗；若尚无结果且未在执行中，则自动执行零风险阶段 1 静态检查。
    pub(super) fn open_wifi_self_test_modal(&mut self, cx: &mut Context<Self>) {
        self.join_code.hide();
        self.disable_history_confirm_open = false;
        self.close_popovers(cx);
        self.clear_confirmation(cx);
        self.wifi_self_test.open = true;
        let snapshot = self.snapshot(cx);
        let report = &snapshot.p2p.self_test;
        let already_running = self.is_wifi_self_test_running(report);
        let has_existing_result =
            !report.steps.is_empty() || !matches!(report.phase, WifiSelfTestPhase::Idle);
        if !already_running && !has_existing_result {
            self.start_wifi_self_test(false, false, cx);
        } else {
            cx.notify();
        }
    }

    /// 仅收起自检弹窗并将焦点归还设置弹窗，不中止后台可能正在进行的受控并发实测。
    pub(super) fn close_wifi_self_test_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.wifi_self_test.open = false;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// 供「设备互联」与「诊断」入口行及弹窗头部胶囊共用的单源等级文案与语义色。
    pub(super) fn wifi_self_test_grade_display(
        &self,
        p2p: &P2pView,
        palette: ThemePalette,
    ) -> (String, Hsla, Hsla) {
        let report = &p2p.self_test;
        if self.is_wifi_self_test_stage2_running(report) {
            return (
                tr("正在执行受控并发实测", "Running Stage 2 live test").to_owned(),
                palette.accent,
                palette.accent_bg,
            );
        }
        if self.is_wifi_self_test_stage1_running(report) {
            return (
                tr("正在执行基础静态检测", "Running Stage 1 static check").to_owned(),
                palette.accent,
                palette.accent_bg,
            );
        }
        let grade_text = p2p.self_test_grade_label();
        let label = if report.primary_interruptions > 0 {
            match current_locale() {
                Locale::ZhCn => {
                    format!("{grade_text}（主网中断 {} 次）", report.primary_interruptions)
                }
                Locale::EnUs => format!(
                    "{grade_text} ({} primary interruptions)",
                    report.primary_interruptions
                ),
            }
        } else {
            grade_text.to_owned()
        };
        let (fg, bg) = match report.parsed_grade() {
            Some(WifiSelfTestGrade::Verified) => (palette.connected, palette.connected_bg),
            Some(WifiSelfTestGrade::LocalGoVerified | WifiSelfTestGrade::Stage1Ready) => {
                (palette.accent, palette.accent_bg)
            }
            Some(
                WifiSelfTestGrade::Unstable
                | WifiSelfTestGrade::Cancelled
                | WifiSelfTestGrade::Unsupported,
            ) => (palette.warning, palette.warning_bg),
            Some(WifiSelfTestGrade::Failed) => (palette.danger, palette.danger_bg),
            Some(WifiSelfTestGrade::Unverified) | None => {
                (palette.text_muted, palette.subtle_btn_bg)
            }
        };
        (label, fg, bg)
    }

    /// 诊断页「可执行操作」卡片内的无线网卡兼容性自检入口行。
    pub(super) fn render_wifi_self_test_entry(
        &self,
        p2p: &P2pView,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (grade_label, grade_color, _) = self.wifi_self_test_grade_display(p2p, palette);
        let label = wifi_self_test_title();
        div()
            .id("diag-wifi-selftest-entry")
            .debug_selector(|| "diag-wifi-selftest-entry".into())
            .role(Role::Button)
            .aria_label(label)
            .group("diag-wifi-selftest-entry-group")
            .w_full()
            .h(px(42.0))
            .border_b_1()
            .border_color(palette.surface_hover)
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_wifi_self_test_modal(cx);
                window.focus(&this.wifi_self_test.focus_handle, cx);
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        div()
                            .debug_selector(|| "diag-wifi-selftest-grade".into())
                            .max_w_full()
                            .truncate()
                            .text_size(px(FONT_BODY_COMPACT))
                            .text_color(grade_color)
                            .child(grade_label),
                    )
                    .child(
                        svg()
                            .path("icons/chevron_right.svg")
                            .size(px(16.0))
                            .flex_shrink_0()
                            .text_color(palette.text_muted)
                            .group_hover("diag-wifi-selftest-entry-group", move |s| {
                                s.text_color(palette.text_primary)
                            }),
                    ),
            )
    }

    /// 浮于设置弹窗之上的无线网卡兼容性自检独立居中弹窗。
    pub(super) fn render_wifi_self_test_modal(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let snapshot = self.snapshot(cx);
        let p2p = &snapshot.p2p;
        let report = &p2p.self_test;
        let running_stage1 = self.is_wifi_self_test_stage1_running(report);
        let running_stage2 = self.is_wifi_self_test_stage2_running(report);
        let is_running = running_stage1 || running_stage2;
        let (grade_label, grade_color, badge_bg) = self.wifi_self_test_grade_display(p2p, palette);

        let summary_text = if !report.summary.trim().is_empty() {
            report.summary.clone()
        } else {
            tr(
                "阶段 1 执行零断网风险的静态环境检查；阶段 2 在主网保护下实测虚拟网卡并发建组能力。",
                "Stage 1 runs zero-risk static checks; Stage 2 tests virtual adapter concurrency while protecting your primary network.",
            )
            .to_owned()
        };

        let header = div()
            .w_full()
            .flex_shrink_0()
            .pl_5()
            .pr_4()
            .pt_4()
            .pb_3()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .debug_selector(|| "diag-wifi-selftest-title".into())
                                    .flex_shrink_0()
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(wifi_self_test_title()),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "diag-wifi-selftest-modal-grade".into())
                                    .min_w_0()
                                    .h(px(22.0))
                                    .px_2p5()
                                    .rounded_full()
                                    .bg(badge_bg)
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(FONT_CAPTION_COMPACT))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(grade_color)
                                            .child(grade_label),
                                    ),
                            ),
                    )
                    .child(
                        ui_icon_button(
                            "diag-wifi-selftest-close",
                            "icons/close.svg",
                            palette.text_secondary,
                            palette,
                        )
                        .with_hint(
                            tr(
                                "关闭无线网卡兼容性自检",
                                "Close Wi-Fi compatibility self-test",
                            ),
                            palette,
                        )
                        .debug_selector(|| "diag-wifi-selftest-close".into())
                        .rounded_full()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_wifi_self_test_modal(window, cx);
                        })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(18.0))
                    .text_color(palette.text_secondary)
                    .child(summary_text),
            );

        let body = if report.steps.is_empty() {
            div()
                .mx_5()
                .py_8()
                .px_4()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(FONT_BODY_SM))
                .text_color(if is_running {
                    palette.text_secondary
                } else {
                    palette.text_muted
                })
                .child(if is_running {
                    tr(
                        "正在采集无线网卡与系统网络环境信息…",
                        "Collecting Wi-Fi adapter and system network details…",
                    )
                } else {
                    tr(
                        "尚未执行检测，可点击下方按钮开始检测。",
                        "No check results yet. Click below to start.",
                    )
                })
                .into_any_element()
        } else {
            let total = report.steps.len();
            let mut list = div()
                .id("diag-wifi-selftest-steps")
                .debug_selector(|| "diag-wifi-selftest-steps".into())
                .mx_5()
                .max_h(px(288.0))
                .overflow_y_scroll()
                .px_3p5()
                .py_1p5()
                .rounded(px(RADIUS_CARD_SM))
                .bg(palette.surface_subtle)
                .flex()
                .flex_col();
            for (idx, step) in report.steps.iter().enumerate() {
                let (status_label, status_color) = self_test_step_display(step.status, palette);
                let is_last = idx + 1 == total;
                list = list.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .py_2()
                        .when(!is_last, |row| {
                            row.border_b_1().border_color(palette.surface_hover)
                        })
                        .when(is_last, |row| {
                            row.debug_selector(|| "diag-wifi-selftest-step-last".into())
                        })
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(FONT_BODY_COMPACT))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.text_primary)
                                        .child(format!("{}. {}", step.index, step.title)),
                                )
                                .when(!step.detail.trim().is_empty(), |col| {
                                    col.child(
                                        div()
                                            .w_full()
                                            .text_size(px(FONT_CAPTION))
                                            .line_height(px(17.0))
                                            .text_color(palette.text_secondary)
                                            .child(step.detail.trim().to_owned()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .pt_0p5()
                                .text_size(px(FONT_CAPTION))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(status_color)
                                .child(status_label),
                        ),
                );
            }
            list.into_any_element()
        };

        let stage1_label = if running_stage1 {
            tr("正在检测…", "Checking…")
        } else if report.steps.is_empty() {
            tr("检测无线网卡兼容性", "Check Compatibility")
        } else {
            tr("重新检测", "Re-check")
        };
        let stage1_btn = ui_button(
            "diag-wifi-selftest-stage1-btn",
            stage1_label,
            ButtonVariant::Subtle,
            ButtonSize::Lg,
            palette,
        )
        .debug_selector(|| "diag-wifi-selftest-stage1".into())
        .when(is_running, |btn| btn.opacity(0.55))
        .when(!is_running, |btn| {
            btn.on_click(cx.listener(|this, _, _, cx| {
                this.start_wifi_self_test(false, false, cx);
            }))
        });

        let right_action = if running_stage2 {
            ui_button(
                "diag-wifi-selftest-cancel-btn",
                tr("取消实测", "Cancel Test"),
                ButtonVariant::DangerTint,
                ButtonSize::Lg,
                palette,
            )
            .debug_selector(|| "diag-wifi-selftest-cancel".into())
            .on_click(cx.listener(|this, _, _, cx| {
                this.cancel_wifi_self_test(cx);
            }))
        } else {
            ui_button(
                "diag-wifi-selftest-stage2-btn",
                tr("启动受控并发实测", "Run Concurrent Test"),
                ButtonVariant::Primary,
                ButtonSize::Lg,
                palette,
            )
            .debug_selector(|| "diag-wifi-selftest-stage2".into())
            .when(running_stage1, |btn| btn.opacity(0.55))
            .when(!running_stage1, |btn| {
                btn.on_click(cx.listener(|this, _, _, cx| {
                    this.start_wifi_self_test(true, false, cx);
                }))
            })
        };

        let footer = div()
            .w_full()
            .flex_shrink_0()
            .px_5()
            .pt_3p5()
            .pb_4()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .child(stage1_btn)
            .child(right_action);

        let dialog = ui_popover_surface("diag-wifi-selftest-dialog", palette)
            .debug_selector(|| "diag-wifi-selftest-dialog".into())
            .w(px(520.0))
            .max_w_full()
            .rounded(px(RADIUS_DIALOG))
            .border_1()
            .border_color(palette.border)
            .child(header)
            .child(body)
            .child(footer);

        let weak = cx.weak_entity();
        ui_popover_backdrop("diag-wifi-selftest-backdrop", move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.close_wifi_self_test_modal(window, cx);
            });
        })
        .debug_selector(|| "diag-wifi-selftest-backdrop".into())
        .focus_trap_scope(25, &self.wifi_self_test.focus_handle, cx)
        .bg(palette.scrim_light)
        .px_4()
        .py_6()
        .flex()
        .items_center()
        .justify_center()
        .child(ui_modal_dialog(
            "diag-wifi-selftest-modal-a11y",
            wifi_self_test_title(),
            dialog,
        ))
    }

    fn start_wifi_self_test(
        &mut self,
        include_stage2: bool,
        emit_start_toast: bool,
        cx: &mut Context<Self>,
    ) {
        if self.wifi_self_test.running {
            return;
        }
        self.wifi_self_test.request_generation =
            self.wifi_self_test.request_generation.wrapping_add(1);
        let generation = self.wifi_self_test.request_generation;
        self.wifi_self_test.running = true;
        self.wifi_self_test.running_stage2 = include_stage2;
        let client = self.client.clone();
        if emit_start_toast && !self.wifi_self_test.open {
            self.show_toast(
                if include_stage2 {
                    tr(
                        "正在启动受控并发实测（全程保护主网络）…",
                        "Starting controlled concurrency test (primary network protected)…",
                    )
                } else {
                    tr(
                        "正在执行无线网卡基础兼容性检测…",
                        "Running basic Wi-Fi compatibility check…",
                    )
                },
                cx,
            );
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = client.diagnostics().run_wifi_self_test(include_stage2).await;
            let _ = this.update(cx, |this, cx| {
                if this.wifi_self_test.request_generation != generation {
                    this.refresh_now(Domain::Device, cx);
                    return;
                }
                this.wifi_self_test.running = false;
                this.wifi_self_test.running_stage2 = false;
                match result {
                    Ok(report) => {
                        let phase = report.phase;
                        this.update_snapshot(Domain::Device, cx, |snapshot| {
                            snapshot.p2p.self_test = report;
                        });
                        this.refresh_now(Domain::Device, cx);
                        if !this.wifi_self_test.open {
                            match phase {
                                WifiSelfTestPhase::Cancelled => {
                                    this.show_toast(
                                        tr(
                                            "无线网卡并发实测已取消",
                                            "Wi-Fi concurrency test cancelled",
                                        ),
                                        cx,
                                    );
                                }
                                WifiSelfTestPhase::Failed => {
                                    this.show_toast(
                                        tr(
                                            "无线网卡兼容性自检未通过，可打开自检弹窗查看详情",
                                            "Wi-Fi compatibility self-test failed; open the self-test dialog for details",
                                        ),
                                        cx,
                                    );
                                }
                                _ => {
                                    this.show_toast(
                                        tr(
                                            "无线网卡兼容性自检已完成",
                                            "Wi-Fi compatibility self-test completed",
                                        ),
                                        cx,
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("执行无线网卡兼容性自检失败：{err}"),
                                Locale::EnUs => {
                                    format!("Failed to run Wi-Fi compatibility self-test: {err}")
                                }
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_wifi_self_test(&mut self, cx: &mut Context<Self>) {
        self.wifi_self_test.request_generation =
            self.wifi_self_test.request_generation.wrapping_add(1);
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.diagnostics().cancel_wifi_self_test().await;
            let _ = this.update(cx, |this, cx| {
                this.wifi_self_test.running = false;
                this.wifi_self_test.running_stage2 = false;
                match result {
                    Ok(report) => {
                        this.update_snapshot(Domain::Device, cx, |snapshot| {
                            snapshot.p2p.self_test = report;
                        });
                        this.refresh_now(Domain::Device, cx);
                        if !this.wifi_self_test.open {
                            this.show_toast(
                                tr(
                                    "已取消无线网卡并发实测",
                                    "Wi-Fi concurrency test cancelled",
                                ),
                                cx,
                            );
                        }
                    }
                    Err(err) => {
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("取消无线网卡实测失败：{err}"),
                                Locale::EnUs => {
                                    format!("Failed to cancel Wi-Fi concurrency test: {err}")
                                }
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn self_test_step_display(status: SelfTestStepStatus, palette: ThemePalette) -> (&'static str, Hsla) {
    match status {
        SelfTestStepStatus::Pending => (tr("待执行", "Pending"), palette.text_muted),
        SelfTestStepStatus::Running => (tr("检测中", "Running"), palette.accent),
        SelfTestStepStatus::Passed => (tr("通过", "Passed"), palette.connected),
        SelfTestStepStatus::Warning => (tr("告警", "Warning"), palette.warning),
        SelfTestStepStatus::Failed => (tr("失败", "Failed"), palette.danger),
        SelfTestStepStatus::Skipped => (tr("跳过", "Skipped"), palette.text_muted),
    }
}
