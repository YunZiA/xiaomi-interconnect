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
        LanReceiverState::SignedOut => tr!(common::signed_out),
        LanReceiverState::Missing => tr!(lan_receiver::no_receiver_certificate),
        LanReceiverState::Invalid => tr!(lan_receiver::incomplete_receiver_profile),
        LanReceiverState::Disabled => tr!(common::off),
        LanReceiverState::Waiting => tr!(lan_receiver::waiting_for_xiaomi_pc_services),
        LanReceiverState::Failed => tr!(lan_receiver::could_not_start_turn_off_and_retry),
        LanReceiverState::Listening => tr!(lan_receiver::listening),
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
            Missing | Disabled if !profile.identity_ready => tr!(lan_receiver::verify_your_xiaomi_pc_identity_first),
            Missing => tr!(lan_receiver::certificate_required),
            Disabled => tr!(lan_receiver::stay_on_wifi),
            Listening => tr!(lan_receiver::lan_target_hint),
            _ => status(state),
        };
        let can_toggle = !self.setting_in_progress && !matches!(state, SignedOut | Invalid)
            && (state.enabled() || profile.identity_ready);
        let confirm_key = key.clone();
        div().w_full().flex().flex_col()
            .child(ui_switch_row_enabled(
                "ctrl-lan-receiver", tr!(lan_receiver::lan_only_receiving), Some(subtitle), state.enabled(),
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
                        None, tr!(lan_receiver::could_not_update_lan_receiving), cx,
                    );
                }),
            ))
            .when(confirming, |row| row.child(
                div().w_full().flex().items_center().gap_2().pb_2().border_b_1().border_color(palette.surface_hover)
                    .child(div().flex_1().min_w_0().text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                        .child(tr!(lan_receiver::enable_confirm)))
                    .child(ui_button("ctrl-lan-enrol", tr!(lan_receiver::request_and_enable), ButtonVariant::AccentTint, ButtonSize::Sm, palette)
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
                            view.show_toast(tr!(lan_receiver::requesting_receiver_certificate), cx);
                            view.update_setting(
                                |_| {},
                                move |client| async move { client.settings().enrol_lan_receiver(generation).await },
                                Some(tr!(lan_receiver::lan_receiving_enabled)),
                                tr!(lan_receiver::certificate_failed), cx,
                            );
                        }))),
            ))
    }
}
