//! 首次开通必须在展示独立证书说明后再次确认，普通开关只能复用已签发的接收档案。

use super::ControlCenterModal;
use crate::application_api::{DeviceMode, DeviceProfileState, LanReceiverState};
use crate::gpui_app::{
    components::{tokens::FONT_CAPTION, ui_button, ui_switch_row_enabled, ButtonSize, ButtonVariant},
    store::Confirmable, theme::ThemePalette,
};
use gpui::{div, prelude::*, px, Context, Div};

pub(super) fn status(state: LanReceiverState) -> &'static str {
    match state {
        LanReceiverState::SignedOut => "未登录",
        LanReceiverState::Missing => "未申请接收证书",
        LanReceiverState::Invalid => "接收档案不完整",
        LanReceiverState::Disabled => "已关闭",
        LanReceiverState::Waiting => "等待小米电脑互联服务启动",
        LanReceiverState::Failed => "启动失败，请关闭后重试",
        LanReceiverState::Listening => "正在监听",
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
            Missing | Disabled if !profile.identity_ready => "请先完成小米电脑身份认证",
            Missing => "首次开启需申请独立接收证书，保留小米电脑身份",
            Disabled => "同网接收文件时保持当前 Wi-Fi 连接",
            Listening => "在手机分享页选择带“局域网”后缀的电脑，接收时不会切换 Wi-Fi",
            _ => status(state),
        };
        let can_toggle = !self.setting_in_progress && !matches!(state, SignedOut | Invalid)
            && (state.enabled() || profile.identity_ready);
        let confirm_key = key.clone();
        div().w_full().flex().flex_col()
            .child(ui_switch_row_enabled(
                "ctrl-lan-receiver", "纯局域网接收", Some(subtitle), state.enabled(),
                can_toggle, confirming, palette, cx.listener(move |view, _, _, cx| {
                    let current = view.snapshot(cx).device_profile;
                    if !can_toggle || view.setting_in_progress || current.mode != DeviceMode::XiaomiPc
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
                        None, "更改局域网接收失败", cx,
                    );
                }),
            ))
            .when(confirming, |row| row.child(
                div().w_full().flex().items_center().gap_2().pb_2().border_b_1().border_color(palette.surface_hover)
                    .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                        .child("将用当前账号向小米申请新设备证书，并开启局域网接收。"))
                    .child(ui_button("ctrl-lan-enrol", "确认申请并开启", ButtonVariant::AccentTint, ButtonSize::Sm, palette)
                        .debug_selector(|| "settings-enrol-lan".into())
                        .on_click(cx.listener(move |view, event: &gpui::ClickEvent, _, cx| {
                            let current = view.snapshot(cx).device_profile;
                            if event.click_count() > 1 || view.setting_in_progress || !current.identity_ready
                                || current.mode != DeviceMode::XiaomiPc || current.lan_receiver != Missing
                                || view.client.account().generation() != generation
                                || view.confirm.as_deref() != Some(&confirm_key)
                                || !view.request_confirm(confirm_key.clone(), cx)
                            {
                                return;
                            }
                            view.show_toast("正在申请局域网接收证书", cx);
                            view.update_setting(
                                |_| {},
                                move |client| async move { client.settings().enrol_lan_receiver(generation).await },
                                Some("局域网接收已开启"), "申请接收证书失败", cx,
                            );
                        }))),
            ))
    }
}
