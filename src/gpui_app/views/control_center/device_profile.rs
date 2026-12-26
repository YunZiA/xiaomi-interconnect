//! 身份切换需经过后台证书预检；仅偏好开关乐观更新，身份选择以后台确认结果为准。

use super::{layout::card, ControlCenterModal};
use crate::application_api::{DeviceMode, DeviceProfileState, MacBookCredentials, TransferPreferences};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::views::page::WorkspacePage;
use crate::gpui_app::{
    components::{
        tokens::{FONT_BODY_LG, FONT_CAPTION},
        ui_button, ui_section_label, ui_segmented_control, ui_switch_row_enabled,
        ButtonSize, ButtonVariant, SegmentedOption, SegmentedSize,
    },
    theme::ThemePalette,
};
use gpui::{div, prelude::*, px, Context, Div};

fn macbook_status(state: MacBookCredentials) -> &'static str {
    match state {
        MacBookCredentials::SignedOut => "未登录",
        MacBookCredentials::Missing => "未配置",
        MacBookCredentials::Present => "待校验",
        MacBookCredentials::Invalid => "校验失败",
        MacBookCredentials::Ready => "已就绪",
    }
}

pub(super) fn diagnostic_rows(state: DeviceProfileState) -> [(&'static str, String); 4] {
    let mode_label = match state.mode {
        DeviceMode::XiaomiPc => "小米电脑",
        DeviceMode::MacBook => "MacBook",
        DeviceMode::XiaomiPad => "小米平板",
    };
    let ready = if state.identity_ready { "已就绪" } else { "未就绪" };
    let network = if state.preferences.prevent_wifi_switch {
        "禁止切网"
    } else if !state.preferences.allow_cross_network {
        "异网直连已关闭"
    } else if state.confirm_network_switch {
        "切网前确认"
    } else {
        "已允许直连切换网络"
    };
    [
        ("当前身份", format!("{mode_label}（{ready}）")),
        ("MacBook 证书", macbook_status(state.macbook_credentials).into()),
        ("局域网接收", super::lan_receiver::status(state.lan_receiver).into()),
        ("切网策略", network.into()),
    ]
}

impl ControlCenterModal {
    pub(super) fn device_mode_row(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let profile = self.snapshot(cx).device_profile;
        let options = [
            (DeviceMode::XiaomiPc, "小米电脑"),
            (DeviceMode::MacBook, "MacBook"),
            (DeviceMode::XiaomiPad, "小米平板"),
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
                            this.show_toast("请先登录小米账号后再切换 MacBook 身份", cx);
                            return;
                        }
                        MacBookCredentials::Missing => {
                            this.show_toast(
                                "尚未申请 MacBook 独立证书，请先在下方点击「申请独立证书」后再切换",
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
                    Some("已切换设备身份"),
                    "切换设备身份失败",
                    cx,
                );
            })),
        }).collect();
        let protocol = match profile.mode {
            DeviceMode::XiaomiPc => "电脑管家兼容协议",
            DeviceMode::MacBook => "Mac 互联协议",
            DeviceMode::XiaomiPad => "平板兼容协议",
        };
        let status = match profile.macbook_credentials {
            MacBookCredentials::SignedOut => "未登录",
            MacBookCredentials::Missing => "MacBook 未配置",
            MacBookCredentials::Present => "MacBook 待校验",
            MacBookCredentials::Invalid => "MacBook 校验失败",
            MacBookCredentials::Ready => "已就绪",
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
                    .child("设备身份"),
            )
            .child(
                div()
                    .debug_selector(|| "settings-device-mode-summary".into())
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary)
                    .child(format!("{protocol}，{status}")),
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
        let label = if confirming { "确认向小米申请" } else { "申请独立证书" };
        div().w_full().flex().items_center().justify_between().gap_2().py_1()
            .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                .child(if confirming {
                    "将用当前小米账号向小米申请新的 MacBook 证书，保留电脑证书。"
                } else {
                    "首次使用 MacBook 须单独授权申请，切换身份不会自动申请。"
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
                    view.show_toast("正在申请 MacBook 独立证书", cx);
                    view.update_setting(
                        |_| {},
                        move |client| async move { client.settings().enrol_new_macbook(generation).await },
                        Some("MacBook 独立证书已就绪"), "申请独立证书失败", cx,
                    );
                })))
    }

    fn change_preferences(&mut self, change: impl FnOnce(&mut TransferPreferences), cx: &mut Context<Self>) {
        let profile = self.snapshot(cx).device_profile;
        let mut preferences = profile.preferences;
        change(&mut preferences);
        self.update_setting(
            |snapshot| {
                snapshot.device_profile.preferences = preferences;
                // 显式保存偏好后以后台单源策略为准，不再乐观强置弹窗确认。
                snapshot.device_profile.confirm_network_switch = false;
            },
            move |client| async move {
                client.settings().set_transfer_preferences(profile.mode, preferences).await
            },
            None, "保存网络与直连偏好失败", cx,
        );
    }

    pub(super) fn network_preferences(&self, palette: ThemePalette, cx: &Context<Self>) -> Div {
        let state = self.snapshot(cx).device_profile;
        let preferences = state.preferences;
        let cross_network = if preferences.prevent_wifi_switch {
            "需先关闭禁止自动切换 Wi-Fi"
        } else if state.confirm_network_switch {
            "每次切网前询问，结束后尝试恢复原网络"
        } else if preferences.allow_cross_network {
            "已授权按需切入手机直连网络，传输结束后自动恢复原网络"
        } else {
            "关闭后仅使用当前局域网，不切换 Wi-Fi"
        };
        let show_macbook_lan_hint =
            state.mode == DeviceMode::XiaomiPad
                && !preferences.permits_p2p();
        div().w_full().flex().flex_col()
            .child(ui_section_label("网络与直连", palette))
            .child(card(palette)
                .when(state.mode == DeviceMode::XiaomiPc, |card| {
                    card.child(self.lan_receiver_row(state, palette, cx))
                })
                .child(ui_switch_row_enabled(
                    "ctrl-prefer-lan", "优先使用局域网", None, preferences.prefer_lan,
                    !self.setting_in_progress, false, palette, cx.listener(|this, _, _, cx| {
                        this.change_preferences(|p| p.prefer_lan = !p.prefer_lan, cx);
                    }),
                ))
                .child(ui_switch_row_enabled(
                    "ctrl-protect-wifi", "禁止自动切换当前 Wi-Fi", Some("适用于文件互传与投屏直连，不影响手动连接个人热点"),
                    preferences.prevent_wifi_switch, !self.setting_in_progress, false, palette,
                    cx.listener(|this, _, _, cx| {
                        this.change_preferences(|p| p.prevent_wifi_switch = !p.prevent_wifi_switch, cx);
                    }),
                ))
                .child(ui_switch_row_enabled(
                    "ctrl-cross-network", "允许直连切换网络", Some(cross_network),
                    preferences.allow_cross_network && !preferences.prevent_wifi_switch,
                    !self.setting_in_progress && !preferences.prevent_wifi_switch,
                    !show_macbook_lan_hint, palette,
                    cx.listener(|this, _, _, cx| {
                        this.change_preferences(|p| p.allow_cross_network = !p.allow_cross_network, cx);
                    }),
                ))
                .when(show_macbook_lan_hint, |card| {
                    card.child(
                        div()
                            .w_full()
                            .py_2()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(
                                "平板身份可能需要直连。可切回小米电脑并开启纯局域网接收。",
                            ),
                    )
                }))
    }
}
