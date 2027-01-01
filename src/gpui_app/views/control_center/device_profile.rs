//! 身份切换需经过后台证书预检；仅偏好开关乐观更新，身份选择以后台确认结果为准。

use super::{layout::card, ControlCenterModal};
use crate::application_api::{
    DeviceMode, DeviceProfileState, IdentityCredentials, NetworkAdvancedSettings, WifiDirectMode,
};
use crate::gpui_app::views::page::WorkspacePage;
use crate::gpui_app::{
    components::{
        tokens::{FONT_BODY_LG, FONT_CAPTION},
        ui_section_label, ui_segmented_control, ui_switch_row_enabled, SegmentedOption, SegmentedSize,
    },
    theme::ThemePalette,
};
use gpui::{div, prelude::*, px, svg, Context, Div, InteractiveElement, StatefulInteractiveElement};

mod credentials;
mod plan;
use credentials::Slot;

fn certificate_status(state: IdentityCredentials) -> &'static str {
    match state {
        IdentityCredentials::SignedOut => tr!(common::signed_out),
        IdentityCredentials::Missing => tr!(identity::not_configured),
        IdentityCredentials::Present => tr!(identity::pending_verification),
        IdentityCredentials::Invalid => tr!(identity::verification_failed),
        IdentityCredentials::Ready => tr!(common::ready),
    }
}

fn identity_name(mode: DeviceMode) -> &'static str {
    match mode {
        DeviceMode::XiaomiPc => tr!(common::xiaomi_pc),
        DeviceMode::MacBook => "MacBook",
        DeviceMode::XiaomiPad => tr!(common::xiaomi_pad),
        DeviceMode::OtherPc => tr!(identity::other_pc),
    }
}

pub(super) fn diagnostic_rows(state: DeviceProfileState) -> [(&'static str, String); 6] {
    let mode_label = identity_name(state.mode);
    let ready = if state.identity_ready {
        tr!(common::ready)
    } else {
        tr!(common::not_ready)
    };
    let network = match state.wifi_direct_mode {
        WifiDirectMode::LanOnly => tr!(common::lan_only),
        WifiDirectMode::ConcurrentOnly => {
            tr!(common::smart_connect_keep_wifi)
        }
        WifiDirectMode::AllowSwitch => {
            if state.confirm_network_switch {
                tr!(identity::allow_network_switch_ask_first)
            } else {
                tr!(identity::allow_network_switch_restore_after)
            }
        }
    };
    let mode_display = tr!(identity::mode_status, mode_label = mode_label, ready = ready);
    [
        (tr!(identity::primary), mode_display),
        (
            tr!(identity::xiaomi_pc_certificate),
            certificate_status(state.pc_credentials).into(),
        ),
        (
            tr!(identity::macbook_certificate),
            certificate_status(state.macbook_credentials).into(),
        ),
        (
            tr!(identity::other_pc_certificate),
            certificate_status(state.other_pc_credentials).into(),
        ),
        if state.custom_identities {
            (tr!(identity::secondary), plan::secondary_status(state))
        } else {
            (
                tr!(identity::secondary_lan_receiver),
                super::lan_receiver::status(state.lan_receiver).into(),
            )
        },
        (tr!(identity::network_policy), network.into()),
    ]
}

impl ControlCenterModal {
    pub(super) fn device_mode_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let profile = self.snapshot(cx).device_profile;
        let generation = self.client.account().generation();
        let options = [
            DeviceMode::XiaomiPc, DeviceMode::MacBook, DeviceMode::XiaomiPad, DeviceMode::OtherPc,
        ].into_iter().enumerate().map(|(idx, mode)| SegmentedOption {
            id: ("ctrl-device-mode", idx).into(),
            label: identity_name(mode).into(),
            selected: profile.mode == mode,
            on_click: Box::new(cx.listener(move |this, _, _, cx| {
                let current = this.snapshot(cx).device_profile;
                if this.setting_in_progress || current.mode == mode || current.mode != profile.mode
                    || this.client.account().generation() != generation
                {
                    return;
                }
                if !this.check_identity_credentials(mode, Slot::Primary, current, cx) {
                    return;
                }
                this.join_code.hide();
                this.clear_confirmation(cx);
                this.update_setting(
                    |_| {},
                    move |client| async move { client.settings().set_device_mode(mode).await },
                    Some(tr!(identity::device_identity_switched)),
                    tr!(identity::failed_to_switch_device_identity),
                    cx,
                );
            })),
        }).collect();
        let summary_text = match profile.mode {
            DeviceMode::XiaomiPc => tr!(identity::pc_manager),
            DeviceMode::XiaomiPad => tr!(identity::tablet),
            DeviceMode::MacBook => certificate_status(profile.macbook_credentials),
            DeviceMode::OtherPc if !profile.identity_ready => certificate_status(profile.other_pc_credentials),
            DeviceMode::OtherPc => tr!(identity::lan_only_beta),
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
                    .child(tr!(identity::primary)),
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
                    .gap_2()
                    .child(description)
                    .child(
                        ui_segmented_control(SegmentedSize::Md, false, palette, options)
                            .debug_selector(|| "settings-device-mode".into())
                            .bg(palette.subtle_btn_hover),
                    ),
            )
            .children(self.identity_enrolment_row(profile, Slot::Primary, palette, cx))
    }

    fn change_wifi_direct_mode(&mut self, direct_mode: WifiDirectMode, cx: &mut Context<Self>) {
        let profile = self.snapshot(cx).device_profile;
        if profile.mode == DeviceMode::OtherPc || profile.wifi_direct_mode == direct_mode {
            return;
        }
        self.update_setting(
            |snapshot| {
                snapshot.device_profile.wifi_direct_mode = direct_mode;
                snapshot.device_profile.preferences.allow_cross_network =
                    direct_mode != WifiDirectMode::LanOnly;
                snapshot.device_profile.preferences.prevent_wifi_switch =
                    direct_mode != WifiDirectMode::AllowSwitch;
                snapshot.device_profile.confirm_network_switch = false;
                snapshot.p2p.wifi_direct_mode = direct_mode;
            },
            move |client| async move {
                client
                    .settings()
                    .set_wifi_direct_mode(profile.mode, direct_mode)
                    .await
            },
            None,
            tr!(identity::failed_to_save_network_mode),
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
            tr!(identity::network_save_failed),
            cx,
        );
    }

    pub(super) fn network_preferences(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let snapshot = self.snapshot(cx);
        let state = snapshot.device_profile;
        if state.mode == DeviceMode::OtherPc {
            return card(palette).child(
                div()
                    .debug_selector(|| "settings-other-pc-lan-only".into())
                    .w_full()
                    .py_2()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(tr!(identity::other_pc_description)),
            );
        }
        let p2p = &snapshot.p2p;
        let show_self_test_status = !matches!(
            p2p.self_test.phase,
            crate::application_api::WifiSelfTestPhase::Idle
        ) || self.is_wifi_self_test_running(&p2p.self_test);
        let self_test_status =
            show_self_test_status.then(|| self.wifi_self_test_grade_display(p2p, palette));
        let current_mode = state.wifi_direct_mode;
        let advanced = state.network_advanced;
        let show_pad_lan_hint =
            state.mode == DeviceMode::XiaomiPad && current_mode != WifiDirectMode::AllowSwitch;

        let mode_options = [
            (
                WifiDirectMode::ConcurrentOnly,
                "ctrl-wifi-mode-concurrent",
                "settings-wifi-mode-concurrent",
                tr!(identity::smart_connect_recommended),
                tr!(identity::concurrent_hint),
            ),
            (
                WifiDirectMode::LanOnly,
                "ctrl-wifi-mode-lan-only",
                "settings-wifi-mode-lan-only",
                tr!(common::lan_only),
                tr!(identity::lan_only_hint),
            ),
            (
                WifiDirectMode::AllowSwitch,
                "ctrl-wifi-mode-allow-switch",
                "settings-wifi-mode-allow-switch",
                tr!(common::allow_network_switch),
                tr!(identity::allow_switch_hint),
            ),
        ];

        let mut mode_card = card(palette);
        for (idx, (mode, row_id, selector, title, subtitle)) in mode_options.into_iter().enumerate()
        {
            let selected = current_mode == mode;
            let is_last = idx == 2;
            mode_card = mode_card.child(
                div()
                    .id(row_id)
                    .debug_selector(move || selector.into())
                    .w_full()
                    .py_2p5()
                    .flex()
                    .items_start()
                    .gap_3()
                    .when(!is_last, |row| {
                        row.border_b_1().border_color(palette.surface_hover)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.change_wifi_direct_mode(mode, cx);
                    }))
                    .child(
                        div()
                            .mt(px(3.0))
                            .size(px(16.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .border_1()
                            .border_color(if selected {
                                palette.accent
                            } else {
                                palette.border
                            })
                            .bg(if selected {
                                palette.accent_bg
                            } else {
                                palette.surface
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(selected, |dot| {
                                dot.child(div().size(px(8.0)).rounded_full().bg(palette.accent))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(FONT_BODY_LG))
                                    .font_weight(if selected {
                                        gpui::FontWeight::MEDIUM
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(if selected {
                                        palette.accent
                                    } else {
                                        palette.text_primary
                                    })
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.text_secondary)
                                    .child(subtitle),
                            ),
                    ),
            );
        }

        let advanced_card = card(palette)
            .child(ui_switch_row_enabled(
                "ctrl-prefer-lan-concurrent",
                tr!(identity::prefer_lan_on_same_network),
                Some(tr!(identity::prefer_lan_hint)),
                advanced.prefer_lan_when_concurrent,
                true,
                false,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.change_network_advanced(
                        |adv| adv.prefer_lan_when_concurrent = !adv.prefer_lan_when_concurrent,
                        cx,
                    );
                }),
            ))
            .child(ui_switch_row_enabled(
                "ctrl-adaptive-rate-limit",
                tr!(identity::adaptive_transfer_speed),
                Some(tr!(identity::throttle_hint)),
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
                tr!(identity::prioritize_screen_mirroring),
                Some(tr!(identity::mirror_priority_hint)),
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
            .when(state.mode == DeviceMode::XiaomiPc && !state.custom_identities, |card| {
                card.child(self.lan_receiver_row(state, palette, cx))
            })
            .when(show_pad_lan_hint, |card| {
                card.child(
                    div()
                        .w_full()
                        .py_2()
                        .border_b_1()
                        .border_color(palette.surface_hover)
                        .text_size(px(FONT_CAPTION))
                        .text_color(palette.text_secondary)
                        .child(tr!(identity::tablet_direct_hint)),
                )
            })
            .child(
                div()
                    .id("ctrl-open-wifi-diagnostics")
                    .debug_selector(|| "settings-open-wifi-diagnostics".into())
                    .role(gpui::Role::Button)
                    .aria_label(super::wifi_self_test::wifi_self_test_title())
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
                            .child(super::wifi_self_test::wifi_self_test_title()),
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
                        if state.identity_plan.secondary.is_some() {
                            tr!(identity::primary_network_direct)
                        } else {
                            tr!(identity::network_direct)
                        },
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
                        tr!(identity::advanced_network),
                        palette,
                    ))
                    .child(advanced_card),
            )
    }
}
