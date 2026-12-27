//! 诊断页按排障优先级自上而下组织：核心总览 → 工具入口 → 蓝牙 → Wi-Fi Direct → 设备身份。

use gpui::{
    div, prelude::*, px, svg, App, ClickEvent, Context, Div, Hsla, InteractiveElement, IntoElement,
    ParentElement, Stateful, StatefulInteractiveElement, Styled, Window,
};

use super::{layout::card, ControlCenterModal};
use crate::application_api::{
    events::Domain, AppError, AppSnapshot, BleView, P2pView, SelfTestStepStatus,
    WifiSelfTestGrade, WifiSelfTestPhase, WifiSelfTestReport,
};
use crate::gpui_app::components::tokens::{
    FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_XS, RADIUS_CARD,
};
use crate::gpui_app::components::{ui_button, ui_kv_row_with_color, ButtonSize, ButtonVariant};
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    pub(super) fn copy_all_button(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let summary = self.client.diagnostics().summary(&self.snapshot(cx));
        ui_button(
            "diag-copy-all-btn",
            "复制全部",
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            palette,
        )
        .debug_selector(|| "settings-copy-all".into())
        .text_color(palette.accent)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.services
                .copy_text_with_toast(summary.clone(), "已复制诊断信息", cx);
        }))
    }

    pub(super) fn render_control_tab_diagnostics(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let snapshot = self.snapshot(cx);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(Self::render_overview_card(&snapshot, palette))
            .children(self.render_firewall_banner(&snapshot, palette, cx))
            .child(self.render_tools_card(palette, cx))
            .child(self.render_ble_section(&snapshot, palette, cx))
            .child(self.render_wifi_section(&snapshot, palette, cx))
            .child(self.render_identity_section(&snapshot, palette, cx))
    }

    /// 当 Windows 防火墙阻拦本程序入站端口时，在诊断页顶部展示显著警示与一键放行入口。
    fn render_firewall_banner(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let warning = snapshot.firewall.remediation_warning()?;
        let detail = if snapshot.firewall.summary.is_empty() {
            warning.to_owned()
        } else {
            format!("{}。{warning}", snapshot.firewall.summary)
        };
        Some(
            div()
                .debug_selector(|| "diag-firewall-banner".into())
                .w_full()
                .px_4()
                .py_3()
                .rounded(px(RADIUS_CARD))
                .bg(palette.warning_bg)
                .border_1()
                .border_color(palette.warning.opacity(0.35))
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(FONT_BODY_SM))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.warning)
                                .child("Windows 防火墙未完全放行入站连接"),
                        )
                        .child(
                            div()
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.text_secondary)
                                .child(detail),
                        ),
                )
                .child(
                    ui_button(
                        "diag-configure-firewall-btn",
                        "一键放行防火墙",
                        ButtonVariant::Primary,
                        ButtonSize::Sm,
                        palette,
                    )
                    .debug_selector(|| "diag-configure-firewall".into())
                    .flex_shrink_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.configure_firewall(cx);
                    })),
                ),
        )
    }

    fn configure_firewall(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.show_toast("正在请求管理员权限配置 Windows 防火墙…", cx);
        cx.spawn(async move |this, cx| {
            let result = client.system().configure_firewall().await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(firewall) => {
                    let still_needs = firewall.needs_remediation();
                    let summary = firewall.summary.clone();
                    this.update_snapshot(Domain::Device, cx, |snapshot| {
                        snapshot.firewall = firewall;
                    });
                    this.refresh_now(Domain::Device, cx);
                    if still_needs {
                        this.show_toast(format!("防火墙规则已提交：{summary}"), cx);
                    } else {
                        this.show_toast("已放行 Windows 防火墙入站规则", cx);
                    }
                    cx.notify();
                }
                Err(AppError::Cancelled) => {
                    this.show_toast("已取消管理员授权，未修改 Windows 防火墙规则", cx);
                }
                Err(err) => {
                    this.show_toast(format!("配置 Windows 防火墙失败：{err}"), cx);
                }
            });
        })
        .detach();
    }

    /// 第一层：服务就绪度、在线设备与当前链路总览，不堆砌重复说明句。
    fn render_overview_card(snapshot: &AppSnapshot, palette: ThemePalette) -> Div {
        let muted = palette.text_muted;
        let ble = &snapshot.ble;
        let wlan_peers = snapshot.devices.iter().filter(|d| d.has_wlan()).count();
        let ble_peers = snapshot.devices.iter().filter(|d| d.has_ble()).count();

        let (service_text, service_color) = if !snapshot.logged_in {
            ("未登录", palette.warning)
        } else if !snapshot.cross_device_flow_enabled {
            ("已暂停", muted)
        } else if !snapshot.device_profile.identity_ready {
            ("证书未就绪", palette.warning)
        } else if snapshot.service_running && snapshot.transport_ready {
            ("运行中", palette.connected)
        } else if snapshot.service_running {
            ("启动中", palette.accent)
        } else {
            ("未运行", muted)
        };

        let peers_color = if snapshot.connected_device_count > 0 {
            palette.connected
        } else {
            muted
        };

        let (link_text, link_color) = if wlan_peers > 0 && ble_peers > 0 {
            ("局域网 + 蓝牙", palette.connected)
        } else if wlan_peers > 0 {
            ("局域网", palette.connected)
        } else if ble_peers > 0 {
            ("蓝牙", palette.accent)
        } else if ble.radio_on == Some(false) {
            ("蓝牙已关闭", palette.warning)
        } else if ble.state == "running" {
            ("空闲", palette.text_primary)
        } else {
            ("未就绪", muted)
        };

        card(palette).py_3().child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap_2()
                .child(metric("服务", service_text, service_color, palette))
                .child(metric(
                    "在线设备",
                    format!("{} 台", snapshot.connected_device_count),
                    peers_color,
                    palette,
                ))
                .child(metric("当前链路", link_text, link_color, palette)),
        )
    }

    /// 第二层：首屏直接可达的排障工具入口，仅在导出进行中显示状态提示。
    fn render_tools_card(&self, palette: ThemePalette, cx: &mut Context<Self>) -> Div {
        let export_status = if self.logs.exporting { "导出中…" } else { "" };
        card(palette)
            .child(tool_entry_row(
                "diag-logs-entry",
                "diag-logs-group",
                "diag-logs",
                "运行日志",
                "",
                false,
                palette,
                cx.listener(|this, _, window, cx| {
                    this.toggle_logs(cx);
                    window.focus(&this.focus_handle, cx);
                }),
            ))
            .child(tool_entry_row(
                "diag-export-entry",
                "diag-export-group",
                "diag-export",
                "导出诊断包",
                export_status,
                true,
                palette,
                cx.listener(|this, _, _, cx| this.export_logs(cx)),
            ))
    }

    /// 第三层：蓝牙运行态、发现认证、剪贴板可用性与底层硬件参数（缺省项不占空行）。
    fn render_ble_section(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let ble = &snapshot.ble;
        let muted = palette.text_muted;
        let value_color = palette.text_primary;
        let ble_line = self.client.diagnostics().ble_summary(ble);
        let has_wlan_peer = snapshot.devices.iter().any(|device| device.has_wlan());

        let (state_text, state_color) = ble_status_display(ble, palette);
        let peers_color = if ble.authenticated_peers > 0 {
            palette.connected
        } else if ble.observed_devices > 0 {
            value_color
        } else {
            muted
        };
        let (clipboard_text, clipboard_color) = if ble.clipboard_ready {
            ("已就绪", palette.connected)
        } else if has_wlan_peer {
            ("走局域网", palette.text_secondary)
        } else {
            ("未就绪", muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> = vec![("状态", state_text, state_color)];
        if !ble.reason.trim().is_empty() {
            rows.push(("失败原因", clip(ble.reason.trim(), 48), palette.danger));
        }
        rows.push((
            "发现 / 认证",
            format!("{} / {} 台", ble.observed_devices, ble.authenticated_peers),
            peers_color,
        ));
        if !ble.observed.is_empty() {
            let observed = ble
                .observed
                .iter()
                .map(|device| clip(&device.device_id, 16))
                .collect::<Vec<_>>()
                .join("、");
            rows.push(("观测设备", observed, value_color));
        }
        rows.push(("剪贴板", clipboard_text.to_owned(), clipboard_color));
        if ble.long_text_refusals > 0 {
            rows.push((
                "长文本未取回",
                format!("{} 次", ble.long_text_refusals),
                palette.warning,
            ));
        }
        rows.push(("角色", capability_summary(ble), muted));
        if let Some(adapter) = ble
            .adapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push(("适配器", adapter.to_owned(), muted));
        }
        if let Some(mtu) = ble.mtu_hint {
            rows.push(("MTU", format!("{mtu} 字节"), muted));
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                "蓝牙",
                "diag-copy-ble-btn",
                "settings-copy-ble",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services
                        .copy_text_with_toast(ble_line.clone(), "已复制蓝牙诊断信息", cx);
                }),
            ))
            .child(kv_card(rows, palette))
    }

    /// 第四层：无线网卡并发能力、主网保护、Wi-Fi Direct 状态与两阶段兼容性自检。
    fn render_wifi_section(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let p2p = &snapshot.p2p;
        let muted = palette.text_muted;
        let p2p_line = self.client.diagnostics().p2p_summary(p2p);
        let wlan_peers = snapshot.devices.iter().filter(|d| d.has_wlan()).count();

        let (state_text, p2p_color) = match p2p.state.as_str() {
            "ready" => ("可用", palette.connected),
            "unsupported" => ("不支持", muted),
            "failed" => ("探测失败", palette.danger),
            _ => ("未探测", muted),
        };
        let (lan_text, lan_color) = if wlan_peers > 0 {
            (format!("{wlan_peers} 台"), palette.connected)
        } else if p2p.lan_peer {
            ("有".to_owned(), palette.connected)
        } else {
            ("无".to_owned(), muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> =
            vec![("状态", state_text.to_owned(), p2p_color)];
        if let Some(vendor_bus) = p2p.vendor_bus_label() {
            rows.push(("芯片与总线", vendor_bus, palette.text_primary));
        }
        if !p2p.driver_version.trim().is_empty() {
            rows.push((
                "驱动版本",
                clip(p2p.driver_version.trim(), 40),
                palette.text_secondary,
            ));
        }
        if let Some(backend) = p2p_backend_display(p2p) {
            rows.push(("后端", backend, palette.text_secondary));
        }
        if p2p.wifi_frequency >= 2400 {
            rows.push(("当前频段与信道", p2p.channel_label(), palette.text_secondary));
        }
        rows.push(("局域网对端", lan_text, lan_color));
        rows.push((
            "STA + GO 并发",
            P2pView::capability_state_label(&p2p.sta_go_state).to_owned(),
            capability_state_color(&p2p.sta_go_state, palette),
        ));
        rows.push((
            "STA + GC 并发",
            P2pView::capability_state_label(&p2p.sta_gc_state).to_owned(),
            capability_state_color(&p2p.sta_gc_state, palette),
        ));
        rows.push((
            "同信道并发",
            P2pView::capability_state_label(&p2p.same_channel_state).to_owned(),
            capability_state_color(&p2p.same_channel_state, palette),
        ));
        rows.push((
            "跨信道并发",
            P2pView::capability_state_label(&p2p.multi_channel_state).to_owned(),
            capability_state_color(&p2p.multi_channel_state, palette),
        ));
        rows.push((
            "直连模式",
            P2pView::direct_mode_label(p2p.wifi_direct_mode).to_owned(),
            palette.text_primary,
        ));
        rows.push((
            "当前路径",
            p2p.active_path_label().to_owned(),
            if p2p.active_path_label() == "空闲" {
                muted
            } else {
                palette.connected
            },
        ));
        let (protection_text, protection_color) = if p2p.protection_healthy {
            ("正常", palette.connected)
        } else {
            ("已触发降级保护", palette.warning)
        };
        rows.push(("主网保护", protection_text.to_owned(), protection_color));
        rows.push((
            "主网中断次数",
            format!("{} 次", p2p.primary_interruptions),
            if p2p.primary_interruptions == 0 {
                palette.connected
            } else {
                palette.warning
            },
        ));
        if p2p.scan_suppressed {
            rows.push(("后台扫描", "投屏期已抑制".to_owned(), palette.accent));
        }
        rows.push((
            "介质广播",
            p2p.advertised_medium_label(),
            if p2p.advertised_medium {
                palette.connected
            } else {
                palette.text_secondary
            },
        ));
        if snapshot.firewall.supported {
            let fw = &snapshot.firewall;
            let fw_color = if fw.needs_remediation() {
                palette.warning
            } else if fw.probe_ok {
                palette.connected
            } else {
                muted
            };
            let fw_text = if fw.summary.is_empty() {
                fw.status_label().to_owned()
            } else {
                fw.summary.clone()
            };
            rows.push(("Windows 防火墙", fw_text, fw_color));
        }
        if let Some(join) = p2p.last_join.as_ref() {
            let join_color = if join.succeeded() {
                palette.connected
            } else {
                palette.danger
            };
            rows.push(("最近入组", p2p.last_join_label(), join_color));
        }
        if p2p.joins > 0 {
            rows.push(("入组统计", p2p.join_stats_label(), palette.text_secondary));
        }

        let recent_error = p2p
            .last_join
            .as_ref()
            .map(|join| join.error.trim())
            .filter(|err| !err.is_empty())
            .or_else(|| {
                let reason = p2p.reason.trim();
                (!reason.is_empty()).then_some(reason)
            });
        if let Some(error) = recent_error {
            rows.push(("失败原因", clip(error, 52), palette.danger));
        }

        let wifi_card = kv_card(rows, palette).child(self.render_wifi_self_test_panel(
            p2p,
            &p2p.self_test,
            palette,
            cx,
        ));

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                "无线网卡与 Wi-Fi Direct",
                "diag-copy-p2p-btn",
                "settings-copy-wifi",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services
                        .copy_text_with_toast(p2p_line.clone(), "已复制 Wi-Fi 诊断信息", cx);
                }),
            ))
            .child(wifi_card)
    }

    /// 无线网卡两阶段兼容性自检区（附着于 Wi-Fi Direct 诊断卡片底部）。
    fn render_wifi_self_test_panel(
        &self,
        p2p: &P2pView,
        report: &WifiSelfTestReport,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_running = self.wifi_self_test_running
            || matches!(
                report.phase,
                WifiSelfTestPhase::RunningStage1 | WifiSelfTestPhase::RunningStage2
            );
        let grade_text = p2p.self_test_grade_label();
        let grade_color = match report.parsed_grade() {
            Some(WifiSelfTestGrade::Verified) => palette.connected,
            Some(WifiSelfTestGrade::LocalGoVerified | WifiSelfTestGrade::Stage1Ready) => {
                palette.accent
            }
            Some(
                WifiSelfTestGrade::Unstable
                | WifiSelfTestGrade::Cancelled
                | WifiSelfTestGrade::Unsupported,
            ) => palette.warning,
            Some(WifiSelfTestGrade::Failed) => palette.danger,
            Some(WifiSelfTestGrade::Unverified) | None => palette.text_muted,
        };

        let mut panel = div()
            .debug_selector(|| "diag-wifi-selftest-panel".into())
            .w_full()
            .pt_2p5()
            .pb_2p5()
            .border_t_1()
            .border_color(palette.surface_hover)
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(FONT_BODY_SM))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .child("无线网卡兼容性自检"),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "diag-wifi-selftest-grade".into())
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(grade_color)
                                    .child(if report.primary_interruptions > 0 {
                                        format!(
                                            "{grade_text}（主网中断 {} 次）",
                                            report.primary_interruptions
                                        )
                                    } else {
                                        grade_text.to_owned()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                ui_button(
                                    "diag-wifi-selftest-stage1-btn",
                                    "检测无线网卡兼容性",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "diag-wifi-selftest-stage1".into())
                                .when(!is_running, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.run_wifi_self_test(false, cx);
                                    }))
                                }),
                            )
                            .child(if is_running {
                                ui_button(
                                    "diag-wifi-selftest-cancel-btn",
                                    "取消实测",
                                    ButtonVariant::DangerTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "diag-wifi-selftest-cancel".into())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_wifi_self_test(cx);
                                }))
                            } else {
                                ui_button(
                                    "diag-wifi-selftest-stage2-btn",
                                    "启动受控并发实测",
                                    ButtonVariant::AccentTint,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "diag-wifi-selftest-stage2".into())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_wifi_self_test(true, cx);
                                }))
                            }),
                    ),
            );

        if !report.summary.trim().is_empty() {
            panel = panel.child(
                div()
                    .w_full()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(report.summary.clone()),
            );
        }

        if !report.steps.is_empty() {
            let mut steps_list = div().w_full().flex().flex_col().gap_1();
            for step in &report.steps {
                let (status_label, status_color) = self_test_step_display(step.status, palette);
                steps_list = steps_list.child(
                    div()
                        .w_full()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(FONT_CAPTION))
                                        .text_color(palette.text_primary)
                                        .child(format!("{}. {}", step.index, step.title)),
                                )
                                .when(!step.detail.trim().is_empty(), |col| {
                                    col.child(
                                        div()
                                            .text_size(px(FONT_XS))
                                            .text_color(palette.text_muted)
                                            .child(clip(step.detail.trim(), 72)),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(FONT_CAPTION))
                                .text_color(status_color)
                                .child(status_label),
                        ),
                );
            }
            panel = panel.child(steps_list);
        }

        panel
    }

    fn run_wifi_self_test(&mut self, include_stage2: bool, cx: &mut Context<Self>) {
        if self.wifi_self_test_running {
            return;
        }
        self.wifi_self_test_running = true;
        let client = self.client.clone();
        self.show_toast(
            if include_stage2 {
                "正在启动受控并发实测（全程保护主网络）…"
            } else {
                "正在执行无线网卡基础兼容性检测…"
            },
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = client.diagnostics().run_wifi_self_test(include_stage2).await;
            let _ = this.update(cx, |this, cx| {
                this.wifi_self_test_running = false;
                match result {
                    Ok(report) => {
                        let phase = report.phase;
                        this.update_snapshot(Domain::Device, cx, |snapshot| {
                            snapshot.p2p.self_test = report;
                        });
                        this.refresh_now(Domain::Device, cx);
                        match phase {
                            WifiSelfTestPhase::Cancelled => {
                                this.show_toast("无线网卡并发实测已取消", cx);
                            }
                            WifiSelfTestPhase::Failed => {
                                this.show_toast("无线网卡兼容性自检未通过，请查看下方步骤详情", cx);
                            }
                            _ => {
                                this.show_toast("无线网卡兼容性自检已完成", cx);
                            }
                        }
                    }
                    Err(err) => {
                        this.show_toast(format!("执行无线网卡兼容性自检失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_wifi_self_test(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.diagnostics().cancel_wifi_self_test().await;
            let _ = this.update(cx, |this, cx| {
                this.wifi_self_test_running = false;
                match result {
                    Ok(report) => {
                        this.update_snapshot(Domain::Device, cx, |snapshot| {
                            snapshot.p2p.self_test = report;
                        });
                        this.refresh_now(Domain::Device, cx);
                        this.show_toast("已取消无线网卡并发实测", cx);
                    }
                    Err(err) => {
                        this.show_toast(format!("取消无线网卡实测失败：{err}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 第五层：设备身份模式、独立证书状态与切网策略。
    fn render_identity_section(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let profile = snapshot.device_profile;
        let profile_rows = super::device_profile::diagnostic_rows(profile);
        let identity_summary = profile_rows
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let primary_color = if profile.identity_ready {
            palette.connected
        } else if snapshot.logged_in {
            palette.warning
        } else {
            palette.text_muted
        };

        let rows: Vec<(&'static str, String, Hsla)> = profile_rows
            .into_iter()
            .enumerate()
            .map(|(index, (key, value))| {
                let color = if index == 0 {
                    primary_color
                } else {
                    palette.text_secondary
                };
                (key, value, color)
            })
            .collect();

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                "设备身份",
                "diag-copy-identity-btn",
                "settings-copy-identity",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        identity_summary.clone(),
                        "已复制设备身份信息",
                        cx,
                    );
                }),
            ))
            .child(kv_card(rows, palette))
    }
}

fn ble_status_display(ble: &BleView, palette: ThemePalette) -> (String, Hsla) {
    if ble.radio_on == Some(false) {
        return ("已关闭".to_owned(), palette.warning);
    }
    match ble.state.as_str() {
        "running" => ("运行中".to_owned(), palette.connected),
        "failed" => ("启动失败".to_owned(), palette.danger),
        "unsupported" => ("不支持".to_owned(), palette.text_muted),
        "not_started" => ("未启动".to_owned(), palette.text_muted),
        _ => (ble.state_label().to_owned(), palette.text_muted),
    }
}

fn capability_state_color(state: &str, palette: ThemePalette) -> Hsla {
    match state.trim().to_ascii_lowercase().as_str() {
        "verified" => palette.connected,
        "advertised" => palette.accent,
        "unstable" => palette.warning,
        _ => palette.text_muted,
    }
}

fn self_test_step_display(status: SelfTestStepStatus, palette: ThemePalette) -> (&'static str, Hsla) {
    match status {
        SelfTestStepStatus::Pending => ("待执行", palette.text_muted),
        SelfTestStepStatus::Running => ("检测中", palette.accent),
        SelfTestStepStatus::Passed => ("通过", palette.connected),
        SelfTestStepStatus::Warning => ("告警", palette.warning),
        SelfTestStepStatus::Failed => ("失败", palette.danger),
        SelfTestStepStatus::Skipped => ("跳过", palette.text_muted),
    }
}

fn p2p_backend_display(p2p: &P2pView) -> Option<String> {
    let backend = p2p.backend_label();
    let iface = p2p.interface.trim();
    match (backend.as_str(), iface.is_empty()) {
        ("—", true) => None,
        ("—", false) => Some(iface.to_owned()),
        (_, true) => Some(backend),
        (_, false) => Some(format!("{backend} ({iface})")),
    }
}

fn metric(title: &'static str, value: impl Into<String>, color: Hsla, palette: ThemePalette) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(FONT_CAPTION))
                .text_color(palette.text_secondary)
                .child(title),
        )
        .child(
            div()
                .truncate()
                .text_size(px(FONT_BODY_LG))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(color)
                .child(value.into()),
        )
}

#[allow(clippy::too_many_arguments)]
fn tool_entry_row(
    row_id: &'static str,
    group_name: &'static str,
    selector: &'static str,
    label: &'static str,
    status: &'static str,
    is_last: bool,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(row_id)
        .debug_selector(move || selector.into())
        .group(group_name)
        .w_full()
        .h(px(46.0))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .when(!is_last, |r| {
            r.border_b_1().border_color(palette.surface_hover)
        })
        .on_click(on_click)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(FONT_BODY_LG))
                .text_color(palette.text_primary)
                .child(label),
        )
        .when(!status.is_empty(), |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(FONT_BODY_SM))
                    .text_color(palette.text_secondary)
                    .child(status),
            )
        })
        .child(
            svg()
                .path("icons/chevron_right.svg")
                .size(px(16.0))
                .flex_shrink_0()
                .text_color(palette.text_muted)
                .group_hover(group_name, move |s| s.text_color(palette.text_primary)),
        )
}

fn section_header_with_copy(
    title: &'static str,
    button_id: &'static str,
    selector: &'static str,
    palette: ThemePalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .pl_4()
        .pr_1()
        .mb_1()
        .child(
            div()
                .text_size(px(FONT_CAPTION))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(palette.text_secondary)
                .child(title),
        )
        .child(
            ui_button(button_id, "复制", ButtonVariant::Ghost, ButtonSize::Sm, palette)
                .debug_selector(move || selector.into())
                .on_click(on_click),
        )
}

fn kv_card(rows: Vec<(&'static str, String, Hsla)>, palette: ThemePalette) -> Div {
    let total = rows.len();
    card(palette).children(rows.into_iter().enumerate().map(|(index, (label, value, color))| {
        let last = index + 1 == total;
        ui_kv_row_with_color(label, &value, color, palette, last)
            .py_1p5()
            .min_h(px(38.0))
            .when(!last, |r| r.border_b_1().border_color(palette.surface_hover))
    }))
}

fn capability_summary(ble: &BleView) -> String {
    let mut roles = Vec::with_capacity(3);
    if ble.observe {
        roles.push("扫描");
    }
    if ble.connect {
        roles.push("中心");
    }
    if ble.serve {
        roles.push("外设");
    }
    if roles.is_empty() {
        "不支持".to_owned()
    } else {
        roles.join("、")
    }
}

fn clip(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut clipped: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}
