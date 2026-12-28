//! 身份切换需经过后台证书预检；仅偏好开关乐观更新，身份选择以后台确认结果为准。

use super::{layout::card, ControlCenterModal};
use crate::application_api::{
    DeviceMode, DeviceProfileState, MacBookCredentials, NetworkAdvancedSettings, WifiDirectMode,
};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::views::page::WorkspacePage;
use crate::gpui_app::{
    components::{
        tokens::{FONT_BODY_LG, FONT_CAPTION},
        ui_button, ui_section_label, ui_segmented_control, ui_switch_row_enabled, ButtonSize,
        ButtonVariant, SegmentedOption, SegmentedSize,
    },
    theme::ThemePalette,
};
use gpui::{div, prelude::*, px, svg, Context, Div, InteractiveElement, StatefulInteractiveElement};

fn macbook_status(state: MacBookCredentials) -> &'static str {
    match state {
        MacBookCredentials::SignedOut => crate::i18n::tr("未登录", "Signed Out"),
        MacBookCredentials::Missing => crate::i18n::tr("未配置", "Not Configured"),
        MacBookCredentials::Present => crate::i18n::tr("待校验", "Pending Verification"),
        MacBookCredentials::Invalid => crate::i18n::tr("校验失败", "Verification Failed"),
        MacBookCredentials::Ready => crate::i18n::tr("已就绪", "Ready"),
    }
}

pub(super) fn diagnostic_rows(state: DeviceProfileState) -> [(&'static str, String); 4] {
    let mode_label = match state.mode {
        DeviceMode::XiaomiPc => crate::i18n::tr("小米电脑", "Xiaomi PC"),
        DeviceMode::MacBook => "MacBook",
        DeviceMode::XiaomiPad => crate::i18n::tr("小米平板", "Xiaomi Pad"),
    };
    let ready = if state.identity_ready {
        crate::i18n::tr("已就绪", "Ready")
    } else {
        crate::i18n::tr("未就绪", "Not Ready")
    };
    let network = match state.wifi_direct_mode {
        WifiDirectMode::LanOnly => crate::i18n::tr("仅使用局域网", "LAN Only"),
        WifiDirectMode::ConcurrentOnly => {
            crate::i18n::tr("智能连接（不断网）", "Smart Connect (Keep Wi-Fi)")
        }
        WifiDirectMode::AllowSwitch => {
            if state.confirm_network_switch {
                crate::i18n::tr(
                    "允许切换网络（切网前确认）",
                    "Allow Network Switch (Ask First)",
                )
            } else {
                crate::i18n::tr(
                    "允许切换网络（结束后恢复原网）",
                    "Allow Network Switch (Restore After)",
                )
            }
        }
    };
    let mode_display = match crate::i18n::current_locale() {
        crate::i18n::Locale::ZhCn => format!("{mode_label}（{ready}）"),
        crate::i18n::Locale::EnUs => format!("{mode_label} ({ready})"),
    };
    [
        (crate::i18n::tr("当前身份", "Identity"), mode_display),
        (
            crate::i18n::tr("MacBook 证书", "MacBook Certificate"),
            macbook_status(state.macbook_credentials).into(),
        ),
        (
            crate::i18n::tr("局域网接收", "LAN Receiver"),
            super::lan_receiver::status(state.lan_receiver).into(),
        ),
        (crate::i18n::tr("网络策略", "Network Policy"), network.into()),
    ]
}

impl ControlCenterModal {
    pub(super) fn device_mode_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let profile = self.snapshot(cx).device_profile;
        let options = [
            (DeviceMode::XiaomiPc, crate::i18n::tr("小米电脑", "Xiaomi PC")),
            (DeviceMode::MacBook, "MacBook"),
            (DeviceMode::XiaomiPad, crate::i18n::tr("小米平板", "Xiaomi Pad")),
        ].into_iter().enumerate().map(|(idx, (mode, label))| SegmentedOption {
            id: ("ctrl-device-mode", idx).into(),
            label: label.into(),
            selected: profile.mode == mode,
            on_click: Box::new(cx.listener(move |this, _, _, cx| {
                let current = this.snapshot(cx).device_profile;
                if this.setting_in_progress || current.mode == mode {
                    return;
                }
                if mode == DeviceMode::MacBook {
                    match current.macbook_credentials {
                        MacBookCredentials::SignedOut => {
                            this.show_toast(
                                crate::i18n::tr(
                                    "请先登录小米账号后再切换 MacBook 身份",
                                    "Sign in to your Xiaomi Account before switching to MacBook identity",
                                ),
                                cx,
                            );
                            return;
                        }
                        MacBookCredentials::Missing => {
                            this.show_toast(
                                crate::i18n::tr(
                                    "尚未申请 MacBook 独立证书，请先在下方点击「申请独立证书」后再切换",
                                    "No MacBook standalone certificate yet. Click Request Certificate below first.",
                                ),
                                cx,
                            );
                            return;
                        }
                        _ => {}
                    }
                }
                this.join_code.hide();
                this.clear_confirmation(cx);
                this.update_setting(
                    |_| {},
                    move |client| async move { client.settings().set_device_mode(mode).await },
                    Some(crate::i18n::tr("已切换设备身份", "Device identity switched")),
                    crate::i18n::tr("切换设备身份失败", "Failed to switch device identity"),
                    cx,
                );
            })),
        }).collect();
        let protocol = match profile.mode {
            DeviceMode::XiaomiPc => crate::i18n::tr("电脑管家兼容协议", "PC Manager protocol"),
            DeviceMode::MacBook => crate::i18n::tr("Mac 互联协议", "Mac Interconnect protocol"),
            DeviceMode::XiaomiPad => crate::i18n::tr("平板兼容协议", "Tablet protocol"),
        };
        let status = match profile.macbook_credentials {
            MacBookCredentials::SignedOut => crate::i18n::tr("未登录", "Signed Out"),
            MacBookCredentials::Missing => {
                crate::i18n::tr("MacBook 未配置", "MacBook not configured")
            }
            MacBookCredentials::Present => {
                crate::i18n::tr("MacBook 待校验", "MacBook pending check")
            }
            MacBookCredentials::Invalid => {
                crate::i18n::tr("MacBook 校验失败", "MacBook check failed")
            }
            MacBookCredentials::Ready => crate::i18n::tr("已就绪", "Ready"),
        };
        let summary_text = match crate::i18n::current_locale() {
            crate::i18n::Locale::ZhCn => format!("{protocol}，{status}"),
            crate::i18n::Locale::EnUs => format!("{protocol}, {status}"),
        };
        let description = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                div()
                    .debug_selector(|| "settings-device-mode-title".into())
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(crate::i18n::tr("设备身份", "Device Identity")),
            )
            .child(
                div()
                    .debug_selector(|| "settings-device-mode-summary".into())
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(summary_text),
            );
        div()
            .w_full()
            .py_2()
            .flex()
            .flex_col()
            .gap_1()
            .border_b_1()
            .border_color(palette.surface_hover)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(description)
                    .child(
                        ui_segmented_control(SegmentedSize::Md, false, palette, options)
                            .debug_selector(|| "settings-device-mode".into())
                            .bg(palette.subtle_btn_hover),
                    ),
            )
            .when(
                profile.macbook_credentials == MacBookCredentials::Missing
                    && self.snapshot(cx).logged_in,
                |row| row.child(self.enrolment_row(palette, cx)),
            )
    }

    fn enrolment_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let generation = self.client.account().generation();
        let key = format!("macbook-enrol-{generation}");
        let confirming = self.confirm.as_deref() == Some(&key);
        let label = if confirming {
            crate::i18n::tr("确认向小米申请", "Confirm Request")
        } else {
            crate::i18n::tr("申请独立证书", "Request Certificate")
        };
        div().w_full().flex().items_center().justify_between().gap_2().py_1()
            .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                .child(if confirming {
                    crate::i18n::tr(
                        "将用当前小米账号向小米申请新的 MacBook 证书，保留电脑证书。",
                        "Request a new MacBook certificate with your current Xiaomi Account while keeping the PC certificate.",
                    )
                } else {
                    crate::i18n::tr(
                        "首次使用 MacBook 须单独授权申请，切换身份不会自动申请。",
                        "First-time MacBook use requires explicit enrolment; switching identity will not enrol automatically.",
                    )
                }))
            .child(ui_button("ctrl-enrol-macbook", label,
                if confirming { ButtonVariant::AccentTint } else { ButtonVariant::Subtle },
                ButtonSize::Sm, palette)
                .debug_selector(|| "settings-enrol-macbook".into())
                .on_click(cx.listener(move |view, event: &gpui::ClickEvent, _, cx| {
                    // 确认说明必须已绘制，首次点击后的连击不能直接触发网络申请。
                    if event.click_count() > 1 || view.setting_in_progress
                        || view.client.account().generation() != generation
                        || view.snapshot(cx).device_profile.macbook_credentials != MacBookCredentials::Missing
                        || confirming != (view.confirm.as_deref() == Some(key.as_str()))
                        || !view.request_confirm(key.clone(), cx)
                    {
                        return;
                    }
                    view.show_toast(
                        crate::i18n::tr(
                            "正在申请 MacBook 独立证书",
                            "Requesting MacBook standalone certificate",
                        ),
                        cx,
                    );
                    view.update_setting(
                        |_| {},
                        move |client| async move { client.settings().enrol_new_macbook(generation).await },
                        Some(crate::i18n::tr(
                            "MacBook 独立证书已就绪",
                            "MacBook standalone certificate is ready",
                        )),
                        crate::i18n::tr("申请独立证书失败", "Failed to request certificate"),
                        cx,
                    );
                })))
    }

    fn change_onehop_direct(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let profile = self.snapshot(cx).device_profile;
        let direct_mode = if enabled {
            WifiDirectMode::AllowSwitch
        } else {
            WifiDirectMode::LanOnly
        };
        let mut advanced = profile.network_advanced;
        advanced.prefer_lan_when_concurrent = true;
        if profile.wifi_direct_mode == direct_mode && profile.network_advanced == advanced {
            return;
        }
        self.update_setting(
            |snapshot| {
                snapshot.device_profile.wifi_direct_mode = direct_mode;
                snapshot.device_profile.network_advanced = advanced;
                snapshot.device_profile.preferences.prefer_lan = true;
                snapshot.device_profile.preferences.allow_cross_network = enabled;
                snapshot.device_profile.preferences.prevent_wifi_switch = !enabled;
                snapshot.device_profile.confirm_network_switch = false;
                snapshot.p2p.wifi_direct_mode = direct_mode;
            },
            move |client| async move {
                client
                    .settings()
                    .set_wifi_direct_mode(profile.mode, direct_mode)
                    .await?;
                client
                    .settings()
                    .set_network_advanced_settings(profile.mode, advanced)
                    .await
            },
            None,
            crate::i18n::tr(
                "保存一碰妙享设置失败",
                "Failed to save One-Hop Direct setting",
            ),
            cx,
        );
    }

    fn change_network_advanced(
        &mut self,
        change: impl FnOnce(&mut NetworkAdvancedSettings),
        cx: &mut Context<Self>,
    ) {
        let profile = self.snapshot(cx).device_profile;
        let mut advanced = profile.network_advanced;
        change(&mut advanced);
        self.update_setting(
            |snapshot| {
                snapshot.device_profile.network_advanced = advanced;
                snapshot.device_profile.preferences.prefer_lan =
                    advanced.prefer_lan_when_concurrent;
            },
            move |client| async move {
                client
                    .settings()
                    .set_network_advanced_settings(profile.mode, advanced)
                    .await
            },
            None,
            crate::i18n::tr("保存高级网络设置失败", "Failed to save advanced network settings"),
            cx,
        );
    }

    pub(super) fn network_preferences(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let snapshot = self.snapshot(cx);
        let state = snapshot.device_profile;
        let p2p = &snapshot.p2p;
        let show_self_test_status = !matches!(
            p2p.self_test.phase,
            crate::application_api::WifiSelfTestPhase::Idle
        ) || self.is_wifi_self_test_running(&p2p.self_test);
        let self_test_status =
            show_self_test_status.then(|| self.wifi_self_test_grade_display(p2p, palette));
        let current_mode = state.wifi_direct_mode;
        let advanced = state.network_advanced;
        let show_macbook_lan_hint =
            state.mode == DeviceMode::XiaomiPad && current_mode != WifiDirectMode::AllowSwitch;

        let onehop_enabled = current_mode == WifiDirectMode::AllowSwitch;
        let mode_card = card(palette).child(ui_switch_row_enabled(
            "ctrl-wifi-onehop",
            crate::i18n::tr("一碰妙享", "One-Hop Direct"),
            Some(crate::i18n::tr(
                "开启后自动启用跨网与 NFC 直连，会使用 P2P 协议，使用途中可能会短暂切换网络（需要无线网卡支持）",
                "Enables P2P fallback for cross-network and NFC transfers; may briefly switch Wi-Fi (requires Wi-Fi adapter).",
            )),
            onehop_enabled,
            true,
            false,
            palette,
            cx.listener(move |this, _, _, cx| {
                this.change_onehop_direct(!onehop_enabled, cx);
            }),
        ));

        let advanced_card = card(palette)
            .child(ui_switch_row_enabled(
                "ctrl-adaptive-rate-limit",
                crate::i18n::tr("自动调整传输速度", "Adaptive Transfer Speed"),
                Some(crate::i18n::tr(
                    "根据主网排队延迟与重传自动限速，保护日常上网体验",
                    "Throttle transfers based on primary network latency to keep browsing smooth",
                )),
                advanced.adaptive_rate_limit,
                true,
                false,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.change_network_advanced(
                        |adv| adv.adaptive_rate_limit = !adv.adaptive_rate_limit,
                        cx,
                    );
                }),
            ))
            .child(ui_switch_row_enabled(
                "ctrl-prioritize-mirror",
                crate::i18n::tr("投屏播放优先", "Prioritize Screen Mirroring"),
                Some(crate::i18n::tr(
                    "投屏期间优先保障流畅度，自动抑制文件互传并暂停后台扫描",
                    "Keep mirroring smooth by pacing file transfers and pausing background scans",
                )),
                advanced.prioritize_mirror,
                true,
                false,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.change_network_advanced(
                        |adv| adv.prioritize_mirror = !adv.prioritize_mirror,
                        cx,
                    );
                }),
            ))
            .when(state.mode == DeviceMode::XiaomiPc, |card| {
                card.child(self.lan_receiver_row(state, palette, cx))
            })
            .when(show_macbook_lan_hint, |card| {
                card.child(
                    div()
                        .w_full()
                        .py_2()
                        .border_b_1()
                        .border_color(palette.surface_hover)
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.text_secondary)
                        .child(crate::i18n::tr(
                            "手机向平板身份发送文件时可能请求直连。可切换到小米电脑并开启「纯局域网接收」，或使用 MacBook 身份。",
                            "Transfers to Xiaomi Pad may request Wi-Fi Direct. For LAN transfers, switch to Xiaomi PC and enable LAN-only receiving, or use the MacBook identity.",
                        )),
                )
            })
            .child(
                div()
                    .id("ctrl-open-wifi-diagnostics")
                    .debug_selector(|| "settings-open-wifi-diagnostics".into())
                    .role(gpui::Role::Button)
                    .aria_label(crate::i18n::tr(
                        "无线网卡兼容性自检",
                        "Wi-Fi Compatibility Self-Test",
                    ))
                    .group("ctrl-wifi-diag-entry")
                    .w_full()
                    .h(px(44.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_wifi_self_test_modal(cx);
                        window.focus(&this.wifi_self_test.focus_handle, cx);
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(FONT_BODY_LG))
                            .text_color(palette.text_primary)
                            .child(crate::i18n::tr(
                                "无线网卡兼容性自检",
                                "Wi-Fi Compatibility Self-Test",
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap_1p5()
                            .when_some(self_test_status, |row, (label, color, _)| {
                                row.child(
                                    div()
                                        .max_w_full()
                                        .truncate()
                                        .text_size(px(FONT_CAPTION))
                                        .text_color(color)
                                        .child(label),
                                )
                            })
                            .child(
                                svg()
                                    .path("icons/chevron_right.svg")
                                    .size(px(16.0))
                                    .flex_shrink_0()
                                    .text_color(palette.text_muted)
                                    .group_hover("ctrl-wifi-diag-entry", move |s| {
                                        s.text_color(palette.text_primary)
                                    }),
                            ),
                    ),
            );

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label(
                        crate::i18n::tr("网络与直连", "Network & Direct"),
                        palette,
                    ))
                    .child(mode_card),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label(
                        crate::i18n::tr("高级网络设置", "Advanced Network"),
                        palette,
                    ))
                    .child(advanced_card),
            )
    }
}
