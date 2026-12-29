//! 首次开通必须在展示独立证书说明后再次确认，普通开关只能复用已签发的接收档案。

use super::ControlCenterModal;
use crate::application_api::{DeviceMode, DeviceProfileState, LanReceiverState};
use crate::gpui_app::{
    components::{tokens::FONT_CAPTION, ui_button, ui_switch_row_enabled, ButtonSize, ButtonVariant},
    store::Confirmable, theme::ThemePalette,
};
use crate::i18n::tr;
use gpui::{div, prelude::*, px, Context, Div};

pub(super) fn status(state: LanReceiverState) -> &'static str {
    match state {
        LanReceiverState::SignedOut => tr("未登录", "Signed Out"),
        LanReceiverState::Missing => tr("未申请接收证书", "No receiver certificate"),
        LanReceiverState::Invalid => tr("接收档案不完整", "Incomplete receiver profile"),
        LanReceiverState::Disabled => tr("已关闭", "Off"),
        LanReceiverState::Waiting => tr("等待小米电脑互联服务启动", "Waiting for Xiaomi PC services"),
        LanReceiverState::Failed => tr("启动失败，请关闭后重试", "Could not start. Turn off and retry."),
        LanReceiverState::Listening => tr("正在监听", "Listening"),
    }
}

impl ControlCenterModal {
    pub(super) fn lan_receiver_row(&self, profile: DeviceProfileState, palette: ThemePalette, cx: &Context<Self>) -> Div {
        use LanReceiverState::*;
        let state = profile.lan_receiver;
        let generation = self.client.account().generation();
        let key = format!("lan-receiver-{generation}");
        let confirming = state == Missing && self.confirm.as_deref() == Some(&key);
        let subtitle = match state {
            Missing | Disabled if !profile.identity_ready => tr(
                "请先完成小米电脑身份认证", "Verify your Xiaomi PC identity first",
            ),
            Missing => tr(
                "首次开启需申请独立接收证书，保留小米电脑身份",
                "Request a separate receiver certificate and keep your Xiaomi PC identity.",
            ),
            Disabled => tr("同网接收文件时保持当前 Wi-Fi 连接", "Receive files over LAN without switching Wi-Fi."),
            Listening => tr(
                "在手机分享页选择带“局域网”后缀的电脑，接收时不会切换 Wi-Fi",
                "On your phone’s share sheet, choose the PC with the LAN suffix in Chinese.",
            ),
            _ => status(state),
        };
        let can_toggle = !self.setting_in_progress && !matches!(state, SignedOut | Invalid)
            && (state.enabled() || profile.identity_ready);
        let confirm_key = key.clone();
        div().w_full().flex().flex_col()
            .child(ui_switch_row_enabled(
                "ctrl-lan-receiver", tr("纯局域网接收", "LAN-only receiving"), Some(subtitle), state.enabled(),
                can_toggle, confirming, palette, cx.listener(move |view, _, _, cx| {
                    let current = view.snapshot(cx).device_profile;
                    if !can_toggle || view.setting_in_progress || current.custom_identities
                        || current.mode != DeviceMode::XiaomiPc
                        || current.lan_receiver != state || view.client.account().generation() != generation
                    {
                        return;
                    }
                    if state == Missing {
                        view.request_confirm(key.clone(), cx);
                        return;
                    }
                    view.update_setting(
                        |_| {},
                        move |client| async move { client.settings().set_lan_receiver(generation, !state.enabled()).await },
                        None, tr("更改局域网接收失败", "Could not update LAN receiving"), cx,
                    );
                }),
            ))
            .when(confirming, |row| row.child(
                div().w_full().flex().items_center().gap_2().pb_2().border_b_1().border_color(palette.surface_hover)
                    .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                        .child(tr(
                            "将用当前账号向小米申请新设备证书，并开启局域网接收。",
                            "Request a new device certificate from Xiaomi with this account and enable LAN receiving.",
                        )))
                    .child(ui_button("ctrl-lan-enrol", tr("确认申请并开启", "Request and Enable"), ButtonVariant::AccentTint, ButtonSize::Sm, palette)
                        .debug_selector(|| "settings-enrol-lan".into())
                        .on_click(cx.listener(move |view, event: &gpui::ClickEvent, _, cx| {
                            let current = view.snapshot(cx).device_profile;
                            if event.click_count() > 1 || view.setting_in_progress || !current.identity_ready
                                || current.custom_identities || current.mode != DeviceMode::XiaomiPc
                                || current.lan_receiver != Missing
                                || view.client.account().generation() != generation
                                || view.confirm.as_deref() != Some(&confirm_key)
                                || !view.request_confirm(confirm_key.clone(), cx)
                            {
                                return;
                            }
                            view.show_toast(tr("正在申请局域网接收证书", "Requesting receiver certificate"), cx);
                            view.update_setting(
                                |_| {},
                                move |client| async move { client.settings().enrol_lan_receiver(generation).await },
                                Some(tr("局域网接收已开启", "LAN receiving enabled")),
                                tr("申请接收证书失败", "Could not request receiver certificate"), cx,
                            );
                        }))),
            ))
    }
}
