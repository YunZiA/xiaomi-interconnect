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
        MacBookCredentials::SignedOut => "登录后可检查 MacBook 证书",
        MacBookCredentials::Missing => "缺少 MacBook 独立证书或档案",
        MacBookCredentials::Present => "切换时将校验 MacBook 证书",
        MacBookCredentials::Invalid => "MacBook 身份校验失败",
        MacBookCredentials::Ready => "MacBook 身份已就绪",
    }
}

pub(super) fn diagnostic_rows(state: DeviceProfileState) -> [(&'static str, String); 3] {
    let ready = if state.identity_ready { "已就绪" } else { "未就绪" };
    let network = if state.preferences.prevent_wifi_switch {
        "禁止切换 Wi-Fi"
    } else if !state.preferences.allow_cross_network {
        "异网直连已关闭"
    } else if state.confirm_network_switch {
        "每次切网前确认"
    } else {
        "兼容模式自动协商"
    };
    [
        ("当前身份", format!("类型 {} · 证书类型 {} · {ready}",
            state.mode.device_type(), state.mode.certificate_type())),
        ("独立档案", macbook_status(state.macbook_credentials).into()),
        ("网络策略", network.into()),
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
                if this.setting_in_progress || this.snapshot(cx).device_profile.mode == mode {
                    return;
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
                    .child(format!("{protocol} · {status}")),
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
                snapshot.device_profile.confirm_network_switch = true;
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
        } else {
            "当前自动协商，修改偏好后每次切网前询问"
        };
        div().w_full().flex().flex_col()
            .child(ui_section_label("网络与直连", palette))
            .child(card(palette)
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
                    !self.setting_in_progress && !preferences.prevent_wifi_switch, true, palette,
                    cx.listener(|this, _, _, cx| {
                        this.change_preferences(|p| p.allow_cross_network = !p.allow_cross_network, cx);
                    }),
                )))
    }
}
