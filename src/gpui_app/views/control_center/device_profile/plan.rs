//! 业务分配始终基于后台确认的完整方案。恢复默认与显式关闭分开，避免覆盖原局域网接收开关。

use super::{card, identity_name, ControlCenterModal, DeviceMode, DeviceProfileState, Slot};
use crate::application_api::{Business, IdentityPlan};
use crate::gpui_app::{
    components::{
        ui_section_label, ui_segmented_control, SegmentedOption, SegmentedSize, FONT_BODY_LG,
        FONT_CAPTION,
    },
    theme::ThemePalette,
    views::page::WorkspacePage,
};
use gpui::{div, prelude::*, px, Context, Div};

pub(super) fn secondary_status(profile: DeviceProfileState) -> String {
    let Some(mode) = profile.identity_plan.secondary else {
        return tr!(common::off).into();
    };
    let status = if profile.secondary_ready {
        tr!(common::ready)
    } else {
        tr!(common::not_ready)
    };
    let name = identity_name(mode);
    tr!(identity::identity_status, name = name, status = status)
}

fn plan_hint(profile: DeviceProfileState) -> &'static str {
    if !profile.custom_identities {
        if profile.mode == DeviceMode::XiaomiPc {
            return if profile.lan_receiver.enabled() {
                tr!(identity::default_lan_enabled)
            } else {
                tr!(identity::default_lan_inherited)
            };
        }
        return tr!(identity::secondary_assignment);
    }
    if profile.identity_plan.secondary.is_none() {
        return tr!(identity::primary_only);
    }
    if !profile.secondary_ready {
        return tr!(identity::secondary_not_ready);
    }
    tr!(identity::secondary_lan_only)
}

fn fixed_owner(owner: Option<DeviceMode>) -> String {
    let Some(mode) = owner else {
        return tr!(identity::unavailable).into();
    };
    let name = identity_name(mode);
    tr!(identity::only_identity, name)
}

fn business_label(business: Business) -> &'static str {
    match business {
        Business::Clipboard => tr!(common::clipboard_sync),
        Business::Send => tr!(identity::send_files),
        Business::Receive => tr!(identity::receive_files),
        Business::RemoteFile => tr!(identity::remote_files),
        Business::Mirror => tr!(identity::mirroring_apps),
        Business::Notification => tr!(common::notification_relay),
        Business::Ring => tr!(identity::ring_device),
        Business::Hotspot => tr!(identity::hotspot_sharing),
    }
}

impl ControlCenterModal {
    fn save_identity_plan(
        &mut self,
        profile: DeviceProfileState,
        generation: u64,
        next: Option<IdentityPlan>,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.snapshot(cx);
        let current = snapshot.device_profile;
        if self.setting_in_progress
            || self.client.account().generation() != generation
            || current.mode != profile.mode
            || current.custom_identities != profile.custom_identities
            || current.identity_plan != profile.identity_plan
        {
            return;
        }
        if !snapshot.logged_in {
            self.show_toast(tr!(identity::sign_in_to_your_xiaomi_account_first), cx);
            return;
        }
        if let Some(secondary) = next.and_then(|plan| plan.secondary) {
            if !self.check_identity_credentials(secondary, Slot::Secondary, current, cx) {
                return;
            }
        }
        self.clear_confirmation(cx);
        self.update_setting(
            |_| {},
            move |client| async move {
                client
                    .settings()
                    .set_identity_plan(generation, profile.mode, next)
                    .await
            },
            next.is_none()
                .then(|| tr!(identity::default_identity_settings_restored)),
            tr!(identity::failed_to_save_identity_settings),
            cx,
        );
    }

    pub(in super::super) fn identity_plan_section(
        &self,
        profile: DeviceProfileState,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Div {
        let generation = self.client.account().generation();
        let default_label = if profile.custom_identities {
            tr!(identity::restore_default)
        } else {
            tr!(identity::default)
        };
        let choices = [
            (default_label, None),
            (tr!(identity::off), Some(IdentityPlan::default())),
        ].into_iter().chain(
            [DeviceMode::XiaomiPc, DeviceMode::MacBook, DeviceMode::OtherPc]
                .into_iter()
                .filter(|mode| *mode != profile.mode)
                .map(|mode| (identity_name(mode), Some(IdentityPlan::pair(profile.mode, mode)))),
        );
        let options = choices.enumerate().map(|(index, (label, plan))| {
            let selected = match plan {
                None => !profile.custom_identities,
                Some(plan) => profile.custom_identities
                    && profile.identity_plan.secondary == plan.secondary,
            };
            SegmentedOption {
                id: ("ctrl-secondary-mode", index).into(),
                label: label.into(),
                selected,
                on_click: Box::new(cx.listener(move |view, _, _, cx| {
                    if !selected {
                        view.save_identity_plan(profile, generation, plan, cx);
                    } else if profile.identity_plan.secondary.is_some() && !profile.secondary_ready {
                        // 重试启动必须原样保留已分配的业务。
                        view.save_identity_plan(profile, generation, Some(profile.identity_plan), cx);
                    }
                })),
            }
        }).collect();
        let controls = div()
            .w_full().py_2().flex().flex_col().gap_1()
            .child(
                div().w_full().flex().items_center().justify_between().gap_2()
                    .child(div().text_size(px(FONT_BODY_LG)).text_color(palette.text_primary)
                        .child(tr!(identity::secondary)))
                    .child(ui_segmented_control(SegmentedSize::Md, false, palette, options)
                        .debug_selector(|| "settings-secondary-mode".into())
                        .bg(palette.subtle_btn_hover)),
            )
            .children(self.identity_enrolment_row(profile, Slot::Secondary, palette, cx))
            .child(
                div().w_full().text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary).child(plan_hint(profile)),
            );
        let mut assignments = card(palette).child(controls);
        if let Some(secondary) = profile.identity_plan.secondary {
            for (index, business) in Business::ALL.into_iter().enumerate() {
                let owner = profile.identity_plan.owner(profile.mode, business);
                let mut row = div().w_full().py_1p5().min_h(px(40.)).flex()
                    .items_center().justify_between().gap_2()
                    .border_t_1().border_color(palette.surface_hover)
                    .child(div().text_size(px(FONT_BODY_LG)).text_color(palette.text_primary)
                        .child(business_label(business)));
                if IdentityPlan::supports(profile.mode, business)
                    && IdentityPlan::supports(secondary, business)
                {
                    let options = [profile.mode, secondary].into_iter().enumerate()
                        .map(|(slot, mode)| SegmentedOption {
                            id: ("ctrl-business-owner", index * 2 + slot).into(),
                            label: identity_name(mode).into(),
                            selected: owner == Some(mode),
                            on_click: Box::new(cx.listener(move |view, _, _, cx| {
                                if owner != Some(mode) {
                                    let mut next = profile.identity_plan;
                                    next.assign(business, mode);
                                    view.save_identity_plan(profile, generation, Some(next), cx);
                                }
                            })),
                        }).collect();
                    row = row.child(
                        ui_segmented_control(SegmentedSize::Sm, false, palette, options)
                            .debug_selector(move || format!("settings-owner-{index}"))
                            .bg(palette.subtle_btn_hover),
                    );
                } else {
                    row = row.child(div()
                        .debug_selector(move || format!("settings-fixed-owner-{index}"))
                        .text_size(px(FONT_CAPTION)).text_color(palette.text_secondary)
                        .child(fixed_owner(owner)));
                }
                assignments = assignments.child(row);
            }
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                tr!(identity::service_assignments),
                palette,
            ))
            .child(assignments)
    }
}
