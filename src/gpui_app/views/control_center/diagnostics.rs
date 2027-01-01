//! 诊断页按「检测结论 → 异常原因 → 可执行操作 → 折叠技术详情」组织。

use gpui::{
    div, prelude::*, px, svg, App, ClickEvent, Context, Div, Hsla, InteractiveElement, IntoElement,
    ParentElement, Role, Stateful, StatefulInteractiveElement, Styled, Window,
};

use super::{layout::card, ControlCenterModal, ControlTab};
use crate::application_api::{events::Domain, AppError, AppSnapshot, BleView, P2pView};
use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION};
use crate::gpui_app::components::{
    ui_button, ui_kv_row_with_color, ui_section_label, ButtonSize, ButtonVariant,
};
use crate::gpui_app::theme::ThemePalette;
use crate::host::device_profile::ActiveDiagnosticPath;

impl ControlCenterModal {
    pub(super) fn copy_all_button(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let summary = self.client.diagnostics().summary(&self.snapshot(cx));
        ui_button(
            "diag-copy-all-btn",
            tr!(diagnostics::copy_all),
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            palette,
        )
        .debug_selector(|| "settings-copy-all".into())
        .text_color(palette.accent)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.services.copy_text_with_toast(
                summary.clone(),
                tr!(diagnostics::diagnostics_copied),
                cx,
            );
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
            .gap_2p5()
            .child(Self::render_conclusion_card(&snapshot, palette))
            .children(Self::render_causes_section(&snapshot, palette))
            .child(self.render_actions_section(&snapshot, palette, cx))
            .child(self.render_tech_details_section(&snapshot, palette, cx))
    }

    fn configure_firewall(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.show_toast(
            tr!(common::firewall_requesting),
            cx,
        );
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
                        this.show_toast(
                            tr!(common::firewall_submitted, summary),
                            cx,
                        );
                    } else {
                        this.show_toast(
                            tr!(common::firewall_allowed),
                            cx,
                        );
                    }
                    cx.notify();
                }
                Err(AppError::Cancelled) => {
                    this.show_toast(
                        tr!(common::firewall_cancelled),
                        cx,
                    );
                }
                Err(err) => {
                    this.show_toast(
                        tr!(common::firewall_failed, err),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// 第一层：面向普通用户的检测结论与「服务 / 在线设备 / 当前链路」概览指标。
    fn render_conclusion_card(snapshot: &AppSnapshot, palette: ThemePalette) -> Div {
        let muted = palette.text_muted;
        let ble = &snapshot.ble;
        let wlan_peers = snapshot.devices.iter().filter(|d| d.has_wlan()).count();
        let ble_peers = snapshot.devices.iter().filter(|d| d.has_ble()).count();

        let (conclusion_text, conclusion_color) = if !snapshot.logged_in {
            (
                tr!(diagnostics::not_signed_in_to_xiaomi_account),
                palette.warning_fg,
            )
        } else if !snapshot.cross_device_flow_enabled {
            (
                tr!(diagnostics::cross_device_flow_is_paused),
                palette.text_secondary,
            )
        } else if !snapshot.device_profile.identity_ready {
            (
                tr!(diagnostics::certificate_missing),
                palette.warning_fg,
            )
        } else if snapshot.firewall.needs_remediation() {
            (
                tr!(diagnostics::firewall_blocked),
                palette.warning_fg,
            )
        } else if ble.radio_on == Some(false) {
            (
                tr!(diagnostics::bluetooth_disabled),
                palette.warning_fg,
            )
        } else if ble.state == "failed" {
            (
                tr!(diagnostics::bluetooth_service_failed_to_start),
                palette.danger,
            )
        } else if !snapshot.service_running {
            (
                tr!(diagnostics::background_service_is_not_running),
                palette.warning_fg,
            )
        } else if !snapshot.transport_ready {
            (
                tr!(diagnostics::background_service_is_starting),
                palette.accent,
            )
        } else if snapshot.connected_device_count > 0 {
            (
                tr!(diagnostics::service_running),
                palette.connected,
            )
        } else {
            (
                tr!(diagnostics::discovery_ready),
                palette.text_primary,
            )
        };

        let (service_text, service_color) = if !snapshot.logged_in {
            (tr!(common::signed_out), palette.warning_fg)
        } else if !snapshot.cross_device_flow_enabled {
            (tr!(common::paused), muted)
        } else if !snapshot.device_profile.identity_ready {
            (tr!(diagnostics::cert_pending), palette.warning_fg)
        } else if snapshot.service_running && snapshot.transport_ready {
            (tr!(common::running), palette.connected)
        } else if snapshot.service_running {
            (tr!(diagnostics::starting), palette.accent)
        } else {
            (tr!(common::stopped), muted)
        };

        let peers_color = if snapshot.connected_device_count > 0 {
            palette.connected
        } else {
            muted
        };

        let (link_text, link_color) = if wlan_peers > 0 && ble_peers > 0 {
            (tr!(diagnostics::lan_bluetooth), palette.connected)
        } else if wlan_peers > 0 {
            (tr!(common::lan), palette.connected)
        } else if ble_peers > 0 {
            (tr!(common::bluetooth), palette.accent)
        } else if ble.radio_on == Some(false) {
            (tr!(diagnostics::bluetooth_off), palette.warning_fg)
        } else if ble.state == "running" {
            (tr!(common::idle), palette.text_primary)
        } else {
            (tr!(common::not_ready), muted)
        };

        let peers_value = tr!(common::device_count, snapshot.connected_device_count);

        card(palette)
            .debug_selector(|| "diag-conclusion-card".into())
            .py_2p5()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .text_size(px(FONT_BODY_LG))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(conclusion_color)
                    .child(conclusion_text),
            )
            .child(
                div()
                    .w_full()
                    .pt_2()
                    .border_t_1()
                    .border_color(palette.surface_hover)
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(metric(
                        tr!(diagnostics::service),
                        service_text,
                        service_color,
                        palette,
                    ))
                    .child(metric(
                        tr!(diagnostics::online_devices),
                        peers_value,
                        peers_color,
                        palette,
                    ))
                    .child(metric(
                        tr!(diagnostics::active_link),
                        link_text,
                        link_color,
                        palette,
                    )),
            )
    }

    /// 第二层：异常原因清单；无异常时不渲染，不占用首屏高度。
    fn render_causes_section(snapshot: &AppSnapshot, palette: ThemePalette) -> Option<Div> {
        let mut causes: Vec<String> = Vec::new();
        let ble = &snapshot.ble;
        let p2p = &snapshot.p2p;

        if !snapshot.logged_in {
            causes.push(
                tr!(diagnostics::signed_out_hint)
                .to_owned(),
            );
        }
        if !snapshot.cross_device_flow_enabled {
            causes.push(
                tr!(diagnostics::continuity_paused)
                .to_owned(),
            );
        }
        if snapshot.logged_in && !snapshot.device_profile.identity_ready {
            causes.push(
                tr!(diagnostics::certificate_missing_hint)
                .to_owned(),
            );
        }
        if let Some(warning) = snapshot.firewall.remediation_warning() {
            let detail = if snapshot.firewall.summary.is_empty() {
                warning.to_owned()
            } else {
                tr!(
                    diagnostics::firewall_warning,
                    summary = snapshot.firewall.summary,
                    warning = warning,
                )
            };
            causes.push(detail);
        }
        if ble.radio_on == Some(false) {
            causes.push(
                tr!(diagnostics::bluetooth_off_hint)
                .to_owned(),
            );
        } else if ble.state == "failed" || !ble.reason.trim().is_empty() {
            let reason = ble.reason.trim();
            if reason.is_empty() {
                causes.push(
                    tr!(diagnostics::bluetooth_failed)
                    .to_owned(),
                );
            } else {
                causes.push(tr!(diagnostics::bluetooth_issue, clip(reason, 64)));
            }
        }
        if p2p.state == "failed" {
            causes.push(
                tr!(diagnostics::direct_probe_failed)
                .to_owned(),
            );
        }
        if let Some(join) = p2p.last_join.as_ref().filter(|join| !join.succeeded()) {
            let err = join.error.trim();
            if err.is_empty() {
                causes.push(
                    tr!(diagnostics::direct_join_warning)
                    .to_owned(),
                );
            } else {
                causes.push(tr!(diagnostics::direct_join_failed, clip(err, 64)));
            }
        }
        if !p2p.protection_healthy || p2p.primary_interruptions > 0 {
            causes.push(
                tr!(diagnostics::primary_protected)
                .to_owned(),
            );
        }
        if ble.long_text_refusals > 0 {
            causes.push(tr!(diagnostics::incomplete_clipboard, ble.long_text_refusals));
        }

        if causes.is_empty() {
            return None;
        }

        let total = causes.len();
        let mut causes_card = card(palette)
            .debug_selector(|| "diag-causes-card".into())
            .py_1();
        for (idx, cause) in causes.into_iter().enumerate() {
            let is_last = idx + 1 == total;
            causes_card = causes_card.child(
                div()
                    .w_full()
                    .py_1p5()
                    .when(!is_last, |row| {
                        row.border_b_1().border_color(palette.surface_hover)
                    })
                    .flex()
                    .items_start()
                    .gap_2()
                    .child(
                        div()
                            .mt(px(6.0))
                            .size(px(6.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(palette.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(FONT_BODY_SM))
                            .line_height(px(18.0))
                            .text_color(palette.text_primary)
                            .child(cause),
                    ),
            );
        }

        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(ui_section_label(tr!(diagnostics::issues_found), palette))
                .child(causes_card),
        )
    }

    /// 第三层：首屏可达的可执行操作（上下文一键修复置顶 + 无线网卡兼容性自检 / 运行日志 / 导出诊断包）。
    fn render_actions_section(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let export_status = if self.logs.exporting {
            tr!(common::exporting)
        } else {
            ""
        };
        let needs_firewall_fix = snapshot.firewall.needs_remediation();
        let needs_interconnect_setup = !snapshot.cross_device_flow_enabled
            || (snapshot.logged_in && !snapshot.device_profile.identity_ready);

        let actions_card = card(palette)
            .debug_selector(|| "diag-actions-card".into())
            .when(needs_firewall_fix, |c| {
                c.child(tool_entry_row(
                    "diag-configure-firewall-btn",
                    "diag-firewall-group",
                    "diag-configure-firewall",
                    tr!(common::allow_in_firewall),
                    tr!(diagnostics::recommended),
                    false,
                    palette,
                    cx.listener(|this, _, _, cx| this.configure_firewall(cx)),
                ))
            })
            .when(needs_interconnect_setup, |c| {
                c.child(tool_entry_row(
                    "diag-goto-interconnect",
                    "diag-goto-interconnect-group",
                    "diag-goto-interconnect",
                    tr!(diagnostics::open_interconnect_settings),
                    "",
                    false,
                    palette,
                    cx.listener(|this, _, window, cx| {
                        this.select_tab(ControlTab::Interconnect, cx);
                        window.focus(&this.focus_handle, cx);
                    }),
                ))
            })
            .child(self.render_wifi_self_test_entry(&snapshot.p2p, palette, cx))
            .child(tool_entry_row(
                "diag-logs-entry",
                "diag-logs-group",
                "diag-logs",
                tr!(common::runtime_logs),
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
                tr!(diagnostics::export_diagnostic_bundle),
                export_status,
                true,
                palette,
                cx.listener(|this, _, _, cx| this.export_logs(cx)),
            ));

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(tr!(diagnostics::actions), palette))
            .child(actions_card)
    }

    /// 第四层：默认折叠的底层技术详情（蓝牙、无线网卡与 Wi-Fi Direct、设备身份）。
    fn render_tech_details_section(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let open = self.diag_tech_details_open;
        let toggle_label = tr!(diagnostics::technical_details);
        let state_hint = if open {
            tr!(common::hide)
        } else {
            tr!(common::show)
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                card(palette).child(
                    div()
                        .id("diag-tech-details-toggle")
                        .debug_selector(|| "diag-tech-details-toggle".into())
                        .role(Role::Button)
                        .aria_label(toggle_label)
                        .aria_expanded(open)
                        .group("diag-tech-details-group")
                        .w_full()
                        .h(px(46.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.diag_tech_details_open = !this.diag_tech_details_open;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(FONT_BODY_LG))
                                .text_color(palette.text_primary)
                                .child(toggle_label),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(FONT_BODY_SM))
                                .text_color(palette.text_secondary)
                                .child(state_hint),
                        )
                        .child(
                            svg()
                                .path(if open {
                                    "icons/chevron_up.svg"
                                } else {
                                    "icons/chevron_down.svg"
                                })
                                .size(px(16.0))
                                .flex_shrink_0()
                                .text_color(palette.text_muted)
                                .group_hover("diag-tech-details-group", move |s| {
                                    s.text_color(palette.text_primary)
                                }),
                        ),
                ),
            )
            .when(open, |section| {
                section
                    .child(self.render_ble_section(snapshot, palette, cx))
                    .child(self.render_wifi_section(snapshot, palette, cx))
                    .child(self.render_identity_section(snapshot, palette, cx))
            })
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
            (tr!(common::ready), palette.connected)
        } else if has_wlan_peer {
            (tr!(diagnostics::via_lan), palette.text_secondary)
        } else {
            (tr!(common::not_ready), muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> =
            vec![(tr!(diagnostics::status), state_text, state_color)];
        if !ble.reason.trim().is_empty() {
            rows.push((
                tr!(diagnostics::failure_reason),
                clip(ble.reason.trim(), 48),
                palette.danger,
            ));
        }
        rows.push((
            tr!(diagnostics::observed_auth),
            tr!(
                diagnostics::peer_counts,
                observed = ble.observed_devices,
                authenticated = ble.authenticated_peers,
            ),
            peers_color,
        ));
        if !ble.observed.is_empty() {
            let sep = tr!(common::list_separator);
            let observed = ble
                .observed
                .iter()
                .map(|device| clip(&device.device_id, 16))
                .collect::<Vec<_>>()
                .join(sep);
            rows.push((tr!(diagnostics::observed_devices), observed, value_color));
        }
        rows.push((
            tr!(common::clipboard),
            clipboard_text.to_owned(),
            clipboard_color,
        ));
        if ble.long_text_refusals > 0 {
            rows.push((
                tr!(diagnostics::long_text_refusals),
                tr!(diagnostics::occurrence_count, ble.long_text_refusals),
                palette.warning,
            ));
        }
        rows.push((tr!(diagnostics::roles), capability_summary(ble), muted));
        if let Some(adapter) = ble
            .adapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push((tr!(diagnostics::adapter), adapter.to_owned(), muted));
        }
        if let Some(mtu) = ble.mtu_hint {
            rows.push((
                "MTU",
                tr!(diagnostics::mtu_bytes, mtu),
                muted,
            ));
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                tr!(common::bluetooth),
                "diag-copy-ble-btn",
                "settings-copy-ble",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        ble_line.clone(),
                        tr!(diagnostics::bluetooth_diagnostics_copied),
                        cx,
                    );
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
            "ready" => (tr!(diagnostics::ready), palette.connected),
            "unsupported" => (tr!(diagnostics::unsupported), muted),
            "failed" => (tr!(common::probe_failed), palette.danger),
            _ => (tr!(common::not_probed), muted),
        };
        let (lan_text, lan_color) = if wlan_peers > 0 {
            (
                tr!(common::device_count, wlan_peers),
                palette.connected,
            )
        } else if p2p.lan_peer {
            (tr!(diagnostics::yes).to_owned(), palette.connected)
        } else {
            (tr!(diagnostics::none).to_owned(), muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> =
            vec![(tr!(diagnostics::status), state_text.to_owned(), p2p_color)];
        if let Some(vendor_bus) = p2p.vendor_bus_label() {
            rows.push((
                tr!(diagnostics::chipset_bus),
                vendor_bus,
                palette.text_primary,
            ));
        }
        if !p2p.driver_version.trim().is_empty() {
            rows.push((
                tr!(diagnostics::driver_version),
                clip(p2p.driver_version.trim(), 40),
                palette.text_secondary,
            ));
        }
        if let Some(backend) = p2p_backend_display(p2p) {
            rows.push((tr!(diagnostics::backend), backend, palette.text_secondary));
        }
        if p2p.wifi_frequency >= 2400 {
            rows.push((
                tr!(diagnostics::band_channel),
                p2p.channel_label(),
                palette.text_secondary,
            ));
        }
        rows.push((tr!(diagnostics::lan_peers), lan_text, lan_color));
        rows.push((
            tr!(diagnostics::sta_go_concurrency),
            P2pView::capability_state_label(&p2p.sta_go_state).to_owned(),
            capability_state_color(&p2p.sta_go_state, palette),
        ));
        rows.push((
            tr!(diagnostics::sta_gc_concurrency),
            P2pView::capability_state_label(&p2p.sta_gc_state).to_owned(),
            capability_state_color(&p2p.sta_gc_state, palette),
        ));
        rows.push((
            tr!(diagnostics::same_channel_concurrency),
            P2pView::capability_state_label(&p2p.same_channel_state).to_owned(),
            capability_state_color(&p2p.same_channel_state, palette),
        ));
        rows.push((
            tr!(diagnostics::multi_channel_concurrency),
            P2pView::capability_state_label(&p2p.multi_channel_state).to_owned(),
            capability_state_color(&p2p.multi_channel_state, palette),
        ));
        rows.push((
            tr!(diagnostics::direct_mode),
            P2pView::direct_mode_label(p2p.wifi_direct_mode).to_owned(),
            palette.text_primary,
        ));
        let is_active_path_idle =
            ActiveDiagnosticPath::parse(&p2p.active_path).unwrap_or_default()
                == ActiveDiagnosticPath::Idle;
        rows.push((
            tr!(diagnostics::active_path),
            p2p.active_path_label().to_owned(),
            if is_active_path_idle {
                muted
            } else {
                palette.connected
            },
        ));
        let (protection_text, protection_color) = if p2p.protection_healthy {
            (tr!(diagnostics::healthy), palette.connected)
        } else {
            (tr!(diagnostics::fallback_active), palette.warning)
        };
        rows.push((
            tr!(diagnostics::primary_network_guard),
            protection_text.to_owned(),
            protection_color,
        ));
        rows.push((
            tr!(diagnostics::primary_interruptions),
            tr!(diagnostics::occurrence_count, p2p.primary_interruptions),
            if p2p.primary_interruptions == 0 {
                palette.connected
            } else {
                palette.warning
            },
        ));
        if p2p.scan_suppressed {
            rows.push((
                tr!(diagnostics::background_scan),
                tr!(diagnostics::suppressed_during_mirroring).to_owned(),
                palette.accent,
            ));
        }
        rows.push((
            tr!(diagnostics::medium_broadcast),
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
            rows.push((tr!(diagnostics::windows_firewall), fw_text, fw_color));
        }
        if let Some(join) = p2p.last_join.as_ref() {
            let join_color = if join.succeeded() {
                palette.connected
            } else {
                palette.danger
            };
            rows.push((
                tr!(diagnostics::last_join),
                p2p.last_join_label(),
                join_color,
            ));
        }
        if p2p.joins > 0 {
            rows.push((
                tr!(diagnostics::join_stats),
                p2p.join_stats_label(),
                palette.text_secondary,
            ));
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
            rows.push((
                tr!(diagnostics::failure_reason),
                clip(error, 52),
                palette.danger,
            ));
        }

        let wifi_card = kv_card(rows, palette);

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                tr!(diagnostics::wifi_adapter_wifi_direct),
                "diag-copy-p2p-btn",
                "settings-copy-wifi",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        p2p_line.clone(),
                        tr!(diagnostics::wifi_diagnostics_copied),
                        cx,
                    );
                }),
            ))
            .child(wifi_card)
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
                tr!(diagnostics::device_identity),
                "diag-copy-identity-btn",
                "settings-copy-identity",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        identity_summary.clone(),
                        tr!(diagnostics::device_identity_copied),
                        cx,
                    );
                }),
            ))
            .child(kv_card(rows, palette))
    }
}

fn ble_status_display(ble: &BleView, palette: ThemePalette) -> (String, Hsla) {
    if ble.radio_on == Some(false) {
        return (tr!(common::off).to_owned(), palette.warning);
    }
    match ble.state.as_str() {
        "running" => (tr!(common::running).to_owned(), palette.connected),
        "failed" => (tr!(diagnostics::start_failed).to_owned(), palette.danger),
        "unsupported" => (tr!(diagnostics::unsupported).to_owned(), palette.text_muted),
        "not_started" => (tr!(common::not_started).to_owned(), palette.text_muted),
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
        .role(Role::Button)
        .aria_label(label)
        .group(group_name)
        .w_full()
        .h(px(42.0))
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
            ui_button(
                button_id,
                tr!(common::copy),
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                palette,
            )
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
        roles.push(tr!(diagnostics::scan));
    }
    if ble.connect {
        roles.push(tr!(diagnostics::central));
    }
    if ble.serve {
        roles.push(tr!(diagnostics::peripheral));
    }
    if roles.is_empty() {
        tr!(diagnostics::unsupported).to_owned()
    } else {
        roles.join(tr!(common::list_separator))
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
