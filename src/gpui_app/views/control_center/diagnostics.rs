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
use crate::i18n::{current_locale, tr, Locale};

impl ControlCenterModal {
    pub(super) fn copy_all_button(
        &self,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let summary = self.client.diagnostics().summary(&self.snapshot(cx));
        ui_button(
            "diag-copy-all-btn",
            tr("复制全部", "Copy All"),
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            palette,
        )
        .debug_selector(|| "settings-copy-all".into())
        .text_color(palette.accent)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.services.copy_text_with_toast(
                summary.clone(),
                tr("已复制诊断信息", "Diagnostics copied"),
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
            tr(
                "正在请求管理员权限配置 Windows 防火墙…",
                "Requesting administrator privileges to configure Windows Firewall…",
            ),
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
                            match current_locale() {
                                Locale::ZhCn => format!("防火墙规则已提交：{summary}"),
                                Locale::EnUs => format!("Firewall rule submitted: {summary}"),
                            },
                            cx,
                        );
                    } else {
                        this.show_toast(
                            tr(
                                "已放行 Windows 防火墙入站规则",
                                "Windows Firewall inbound rules allowed",
                            ),
                            cx,
                        );
                    }
                    cx.notify();
                }
                Err(AppError::Cancelled) => {
                    this.show_toast(
                        tr(
                            "已取消管理员授权，未修改 Windows 防火墙规则",
                            "Administrator prompt cancelled; Windows Firewall rules unchanged",
                        ),
                        cx,
                    );
                }
                Err(err) => {
                    this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("配置 Windows 防火墙失败：{err}"),
                            Locale::EnUs => format!("Failed to configure Windows Firewall: {err}"),
                        },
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
                tr("尚未登录小米账号", "Not signed in to Xiaomi Account"),
                palette.warning_fg,
            )
        } else if !snapshot.cross_device_flow_enabled {
            (
                tr("跨设备流转已暂停", "Cross-device flow is paused"),
                palette.text_secondary,
            )
        } else if !snapshot.device_profile.identity_ready {
            (
                tr(
                    "设备身份证书未就绪",
                    "Device identity certificate is not ready",
                ),
                palette.warning_fg,
            )
        } else if snapshot.firewall.needs_remediation() {
            (
                tr(
                    "Windows 防火墙正在阻拦入站连接",
                    "Windows Firewall is blocking inbound connections",
                ),
                palette.warning_fg,
            )
        } else if ble.radio_on == Some(false) {
            (
                tr(
                    "本机蓝牙已关闭，附近设备发现受限",
                    "Bluetooth is off; nearby discovery is limited",
                ),
                palette.warning_fg,
            )
        } else if ble.state == "failed" {
            (
                tr("蓝牙服务启动失败", "Bluetooth service failed to start"),
                palette.danger,
            )
        } else if !snapshot.service_running {
            (
                tr("后台服务未运行", "Background service is not running"),
                palette.warning_fg,
            )
        } else if !snapshot.transport_ready {
            (
                tr("后台服务正在启动", "Background service is starting"),
                palette.accent,
            )
        } else if snapshot.connected_device_count > 0 {
            (
                tr("互联服务运行正常", "Interconnect service is working normally"),
                palette.connected,
            )
        } else {
            (
                tr(
                    "服务已就绪，暂未发现附近设备",
                    "Service is ready; no nearby devices found yet",
                ),
                palette.text_primary,
            )
        };

        let (service_text, service_color) = if !snapshot.logged_in {
            (tr("未登录", "Signed Out"), palette.warning_fg)
        } else if !snapshot.cross_device_flow_enabled {
            (tr("已暂停", "Paused"), muted)
        } else if !snapshot.device_profile.identity_ready {
            (tr("证书未就绪", "Cert Pending"), palette.warning_fg)
        } else if snapshot.service_running && snapshot.transport_ready {
            (tr("运行中", "Running"), palette.connected)
        } else if snapshot.service_running {
            (tr("启动中", "Starting"), palette.accent)
        } else {
            (tr("未运行", "Stopped"), muted)
        };

        let peers_color = if snapshot.connected_device_count > 0 {
            palette.connected
        } else {
            muted
        };

        let (link_text, link_color) = if wlan_peers > 0 && ble_peers > 0 {
            (tr("局域网 + 蓝牙", "LAN + Bluetooth"), palette.connected)
        } else if wlan_peers > 0 {
            (tr("局域网", "LAN"), palette.connected)
        } else if ble_peers > 0 {
            (tr("蓝牙", "Bluetooth"), palette.accent)
        } else if ble.radio_on == Some(false) {
            (tr("蓝牙已关闭", "Bluetooth Off"), palette.warning_fg)
        } else if ble.state == "running" {
            (tr("空闲", "Idle"), palette.text_primary)
        } else {
            (tr("未就绪", "Not Ready"), muted)
        };

        let peers_value = match current_locale() {
            Locale::ZhCn => format!("{} 台", snapshot.connected_device_count),
            Locale::EnUs => snapshot.connected_device_count.to_string(),
        };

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
                        tr("服务", "Service"),
                        service_text,
                        service_color,
                        palette,
                    ))
                    .child(metric(
                        tr("在线设备", "Online Devices"),
                        peers_value,
                        peers_color,
                        palette,
                    ))
                    .child(metric(
                        tr("当前链路", "Active Link"),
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
                tr(
                    "未登录小米账号，无法发现或连接同一账号下的设备。",
                    "Not signed in to your Xiaomi Account, so devices on the same account cannot be discovered or connected.",
                )
                .to_owned(),
            );
        }
        if !snapshot.cross_device_flow_enabled {
            causes.push(
                tr(
                    "跨设备流转总开关处于关闭状态，已暂停发现与互联。",
                    "Cross-device flow is turned off, so discovery and interconnect are paused.",
                )
                .to_owned(),
            );
        }
        if snapshot.logged_in && !snapshot.device_profile.identity_ready {
            causes.push(
                tr(
                    "当前设备身份证书尚未就绪，可能影响手机识别或建立安全连接。",
                    "The current device identity certificate is not ready, which may prevent phones from connecting securely.",
                )
                .to_owned(),
            );
        }
        if let Some(warning) = snapshot.firewall.remediation_warning() {
            let detail = if snapshot.firewall.summary.is_empty() {
                warning.to_owned()
            } else {
                match current_locale() {
                    Locale::ZhCn => format!("{}。{warning}", snapshot.firewall.summary),
                    Locale::EnUs => format!("{}. {warning}", snapshot.firewall.summary),
                }
            };
            causes.push(detail);
        }
        if ble.radio_on == Some(false) {
            causes.push(
                tr(
                    "本机蓝牙开关已关闭，无法通过蓝牙发现附近设备。",
                    "Bluetooth is turned off on this computer, so nearby devices cannot be discovered over Bluetooth.",
                )
                .to_owned(),
            );
        } else if ble.state == "failed" || !ble.reason.trim().is_empty() {
            let reason = ble.reason.trim();
            if reason.is_empty() {
                causes.push(
                    tr(
                        "蓝牙服务启动失败，请检查系统蓝牙权限或驱动状态。",
                        "Bluetooth service failed to start; check system Bluetooth permissions or adapter status.",
                    )
                    .to_owned(),
                );
            } else {
                causes.push(match current_locale() {
                    Locale::ZhCn => format!("蓝牙服务异常：{}", clip(reason, 64)),
                    Locale::EnUs => format!("Bluetooth issue: {}", clip(reason, 64)),
                });
            }
        }
        if p2p.state == "failed" {
            causes.push(
                tr(
                    "无线直连能力探测失败，文件互传可能回退到局域网或蓝牙。",
                    "Direct Wi-Fi capability check failed; file transfers may fall back to LAN or Bluetooth.",
                )
                .to_owned(),
            );
        }
        if let Some(join) = p2p.last_join.as_ref().filter(|join| !join.succeeded()) {
            let err = join.error.trim();
            if err.is_empty() {
                causes.push(
                    tr(
                        "最近一次无线直连加入失败，可尝试改用同一局域网传输。",
                        "The last direct Wi-Fi join failed; try transferring over the same LAN.",
                    )
                    .to_owned(),
                );
            } else {
                causes.push(match current_locale() {
                    Locale::ZhCn => format!("最近一次无线直连失败：{}", clip(err, 64)),
                    Locale::EnUs => format!("Last direct Wi-Fi join failed: {}", clip(err, 64)),
                });
            }
        }
        if !p2p.protection_healthy || p2p.primary_interruptions > 0 {
            causes.push(
                tr(
                    "已触发主网保护降级策略，以避免直连影响当前上网连接。",
                    "Primary network protection fallback is active to keep your current Wi-Fi stable.",
                )
                .to_owned(),
            );
        }
        if ble.long_text_refusals > 0 {
            causes.push(match current_locale() {
                Locale::ZhCn => format!(
                    "近期有 {} 次长文本剪贴板未能通过蓝牙完整取回，建议确保两台设备在同一局域网。",
                    ble.long_text_refusals
                ),
                Locale::EnUs => format!(
                    "{} long clipboard texts could not be fetched over Bluetooth recently; keep both devices on the same LAN.",
                    ble.long_text_refusals
                ),
            });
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
                .child(ui_section_label(tr("异常原因", "Issues Found"), palette))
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
            tr("导出中…", "Exporting…")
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
                    tr("一键放行防火墙", "Allow in Firewall"),
                    tr("推荐修复", "Recommended"),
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
                    tr("前往设备互联设置", "Open Interconnect Settings"),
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
                tr("运行日志", "Runtime Logs"),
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
                tr("导出诊断包", "Export Diagnostic Bundle"),
                export_status,
                true,
                palette,
                cx.listener(|this, _, _, cx| this.export_logs(cx)),
            ));

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(tr("可执行操作", "Actions"), palette))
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
        let toggle_label = tr("技术详情", "Technical Details");
        let state_hint = if open {
            tr("收起", "Hide")
        } else {
            tr("展开", "Show")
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
            (tr("已就绪", "Ready"), palette.connected)
        } else if has_wlan_peer {
            (tr("走局域网", "Via LAN"), palette.text_secondary)
        } else {
            (tr("未就绪", "Not Ready"), muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> =
            vec![(tr("状态", "Status"), state_text, state_color)];
        if !ble.reason.trim().is_empty() {
            rows.push((
                tr("失败原因", "Failure Reason"),
                clip(ble.reason.trim(), 48),
                palette.danger,
            ));
        }
        rows.push((
            tr("发现 / 认证", "Observed / Auth"),
            match current_locale() {
                Locale::ZhCn => format!("{} / {} 台", ble.observed_devices, ble.authenticated_peers),
                Locale::EnUs => format!("{} / {}", ble.observed_devices, ble.authenticated_peers),
            },
            peers_color,
        ));
        if !ble.observed.is_empty() {
            let sep = tr("、", ", ");
            let observed = ble
                .observed
                .iter()
                .map(|device| clip(&device.device_id, 16))
                .collect::<Vec<_>>()
                .join(sep);
            rows.push((tr("观测设备", "Observed Devices"), observed, value_color));
        }
        rows.push((
            tr("剪贴板", "Clipboard"),
            clipboard_text.to_owned(),
            clipboard_color,
        ));
        if ble.long_text_refusals > 0 {
            rows.push((
                tr("长文本未取回", "Long Text Refusals"),
                match current_locale() {
                    Locale::ZhCn => format!("{} 次", ble.long_text_refusals),
                    Locale::EnUs => ble.long_text_refusals.to_string(),
                },
                palette.warning,
            ));
        }
        rows.push((tr("角色", "Roles"), capability_summary(ble), muted));
        if let Some(adapter) = ble
            .adapter
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push((tr("适配器", "Adapter"), adapter.to_owned(), muted));
        }
        if let Some(mtu) = ble.mtu_hint {
            rows.push((
                "MTU",
                match current_locale() {
                    Locale::ZhCn => format!("{mtu} 字节"),
                    Locale::EnUs => format!("{mtu} bytes"),
                },
                muted,
            ));
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .child(section_header_with_copy(
                tr("蓝牙", "Bluetooth"),
                "diag-copy-ble-btn",
                "settings-copy-ble",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        ble_line.clone(),
                        tr("已复制蓝牙诊断信息", "Bluetooth diagnostics copied"),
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
            "ready" => (tr("可用", "Ready"), palette.connected),
            "unsupported" => (tr("不支持", "Unsupported"), muted),
            "failed" => (tr("探测失败", "Probe Failed"), palette.danger),
            _ => (tr("未探测", "Not Probed"), muted),
        };
        let (lan_text, lan_color) = if wlan_peers > 0 {
            (
                match current_locale() {
                    Locale::ZhCn => format!("{wlan_peers} 台"),
                    Locale::EnUs => wlan_peers.to_string(),
                },
                palette.connected,
            )
        } else if p2p.lan_peer {
            (tr("有", "Yes").to_owned(), palette.connected)
        } else {
            (tr("无", "None").to_owned(), muted)
        };

        let mut rows: Vec<(&'static str, String, Hsla)> =
            vec![(tr("状态", "Status"), state_text.to_owned(), p2p_color)];
        if let Some(vendor_bus) = p2p.vendor_bus_label() {
            rows.push((tr("芯片与总线", "Chipset & Bus"), vendor_bus, palette.text_primary));
        }
        if !p2p.driver_version.trim().is_empty() {
            rows.push((
                tr("驱动版本", "Driver Version"),
                clip(p2p.driver_version.trim(), 40),
                palette.text_secondary,
            ));
        }
        if let Some(backend) = p2p_backend_display(p2p) {
            rows.push((tr("后端", "Backend"), backend, palette.text_secondary));
        }
        if p2p.wifi_frequency >= 2400 {
            rows.push((
                tr("当前频段与信道", "Band & Channel"),
                p2p.channel_label(),
                palette.text_secondary,
            ));
        }
        rows.push((tr("局域网对端", "LAN Peers"), lan_text, lan_color));
        rows.push((
            tr("STA + GO 并发", "STA + GO Concurrency"),
            P2pView::capability_state_label(&p2p.sta_go_state).to_owned(),
            capability_state_color(&p2p.sta_go_state, palette),
        ));
        rows.push((
            tr("STA + GC 并发", "STA + GC Concurrency"),
            P2pView::capability_state_label(&p2p.sta_gc_state).to_owned(),
            capability_state_color(&p2p.sta_gc_state, palette),
        ));
        rows.push((
            tr("同信道并发", "Same-Channel Concurrency"),
            P2pView::capability_state_label(&p2p.same_channel_state).to_owned(),
            capability_state_color(&p2p.same_channel_state, palette),
        ));
        rows.push((
            tr("跨信道并发", "Multi-Channel Concurrency"),
            P2pView::capability_state_label(&p2p.multi_channel_state).to_owned(),
            capability_state_color(&p2p.multi_channel_state, palette),
        ));
        rows.push((
            tr("直连模式", "Direct Mode"),
            P2pView::direct_mode_label(p2p.wifi_direct_mode).to_owned(),
            palette.text_primary,
        ));
        let is_active_path_idle =
            ActiveDiagnosticPath::parse(&p2p.active_path).unwrap_or_default()
                == ActiveDiagnosticPath::Idle;
        rows.push((
            tr("当前路径", "Active Path"),
            p2p.active_path_label().to_owned(),
            if is_active_path_idle {
                muted
            } else {
                palette.connected
            },
        ));
        let (protection_text, protection_color) = if p2p.protection_healthy {
            (tr("正常", "Healthy"), palette.connected)
        } else {
            (tr("已触发降级保护", "Fallback Active"), palette.warning)
        };
        rows.push((
            tr("主网保护", "Primary Network Guard"),
            protection_text.to_owned(),
            protection_color,
        ));
        rows.push((
            tr("主网中断次数", "Primary Interruptions"),
            match current_locale() {
                Locale::ZhCn => format!("{} 次", p2p.primary_interruptions),
                Locale::EnUs => p2p.primary_interruptions.to_string(),
            },
            if p2p.primary_interruptions == 0 {
                palette.connected
            } else {
                palette.warning
            },
        ));
        if p2p.scan_suppressed {
            rows.push((
                tr("后台扫描", "Background Scan"),
                tr("投屏期已抑制", "Suppressed during mirroring").to_owned(),
                palette.accent,
            ));
        }
        rows.push((
            tr("介质广播", "Medium Broadcast"),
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
            rows.push((tr("Windows 防火墙", "Windows Firewall"), fw_text, fw_color));
        }
        if let Some(join) = p2p.last_join.as_ref() {
            let join_color = if join.succeeded() {
                palette.connected
            } else {
                palette.danger
            };
            rows.push((tr("最近入组", "Last Join"), p2p.last_join_label(), join_color));
        }
        if p2p.joins > 0 {
            rows.push((
                tr("入组统计", "Join Stats"),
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
                tr("失败原因", "Failure Reason"),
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
                tr("无线网卡与 Wi-Fi Direct", "Wi-Fi Adapter & Wi-Fi Direct"),
                "diag-copy-p2p-btn",
                "settings-copy-wifi",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        p2p_line.clone(),
                        tr("已复制 Wi-Fi 诊断信息", "Wi-Fi diagnostics copied"),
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
                tr("设备身份", "Device Identity"),
                "diag-copy-identity-btn",
                "settings-copy-identity",
                palette,
                cx.listener(move |this, _, _, cx| {
                    this.services.copy_text_with_toast(
                        identity_summary.clone(),
                        tr("已复制设备身份信息", "Device identity copied"),
                        cx,
                    );
                }),
            ))
            .child(kv_card(rows, palette))
    }
}

fn ble_status_display(ble: &BleView, palette: ThemePalette) -> (String, Hsla) {
    if ble.radio_on == Some(false) {
        return (tr("已关闭", "Off").to_owned(), palette.warning);
    }
    match ble.state.as_str() {
        "running" => (tr("运行中", "Running").to_owned(), palette.connected),
        "failed" => (tr("启动失败", "Start Failed").to_owned(), palette.danger),
        "unsupported" => (tr("不支持", "Unsupported").to_owned(), palette.text_muted),
        "not_started" => (tr("未启动", "Not Started").to_owned(), palette.text_muted),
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
                tr("复制", "Copy"),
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
        roles.push(tr("扫描", "Scan"));
    }
    if ble.connect {
        roles.push(tr("中心", "Central"));
    }
    if ble.serve {
        roles.push(tr("外设", "Peripheral"));
    }
    if roles.is_empty() {
        tr("不支持", "Unsupported").to_owned()
    } else {
        roles.join(tr("、", ", "))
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
