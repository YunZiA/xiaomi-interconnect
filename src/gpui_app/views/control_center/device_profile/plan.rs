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
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, Context, Div};

pub(super) fn secondary_status(profile: DeviceProfileState) -> String {
    let Some(mode) = profile.identity_plan.secondary else {
        return tr("已关闭", "Off").into();
    };
    let status = if profile.secondary_ready {
        tr("已就绪", "Ready")
    } else {
        tr("未就绪", "Not Ready")
    };
    let name = identity_name(mode);
    match current_locale() {
        Locale::ZhCn => format!("{name}（{status}）"),
        Locale::EnUs => format!("{name} ({status})"),
    }
}

fn plan_hint(profile: DeviceProfileState) -> &'static str {
    if !profile.custom_identities {
        if profile.mode == DeviceMode::XiaomiPc {
            return if profile.lan_receiver.enabled() {
                tr(
                    "默认方案已开启「纯局域网接收」。选择其他方案会暂停此开关，恢复默认后重新启用。",
                    "LAN-only receiving is on. Another option pauses it until you restore the default.",
                )
            } else {
                tr(
                    "默认方案沿用下方「纯局域网接收」设置。选择副身份可按业务分配，副身份仅使用局域网。",
                    "Default follows LAN-only receiving below. Choose a secondary identity to assign services over LAN.",
                )
            };
        }
        return tr(
            "默认仅使用主身份。选择副身份后可按业务分配，副身份仅使用局域网。",
            "Default uses only the primary identity. Choose a secondary identity to assign services over LAN.",
        );
    }
    if profile.identity_plan.secondary.is_none() {
        return tr(
            "仅使用主身份。选择「恢复默认」可恢复此主身份原有的接收设置。",
            "Only the primary identity is active. Restore the default to use its previous receiving settings.",
        );
    }
    if !profile.secondary_ready {
        return tr(
            "副身份未就绪，分配给它的业务已暂停。请检查证书和跨设备流转开关，再点一次副身份重试。",
            "Secondary services are paused. Check the certificate and Cross-Device Flow, then select the same identity to retry.",
        );
    }
    tr(
        "副身份仅使用局域网。默认优先使用主身份，修改分配会中断当前传输并重新连接。",
        "The secondary identity uses LAN only. Services prefer the primary by default. Changes stop transfers and reconnect devices.",
    )
}

fn fixed_owner(owner: Option<DeviceMode>) -> String {
    let Some(mode) = owner else {
        return tr("不可用", "Unavailable").into();
    };
    let name = identity_name(mode);
    match current_locale() {
        Locale::ZhCn => format!("仅{name}"),
        Locale::EnUs => format!("{name} only"),
    }
}

fn business_label(business: Business) -> &'static str {
    match business {
        Business::Clipboard => tr("同步剪贴板", "Clipboard Sync"),
        Business::Send => tr("发送文件", "Send Files"),
        Business::Receive => tr("接收文件", "Receive Files"),
        Business::RemoteFile => tr("远程文件管理", "Remote Files"),
        Business::Mirror => tr("投屏与应用流转", "Mirroring & Apps"),
        Business::Notification => tr("通知流转", "Notification Relay"),
        Business::Ring => tr("响铃查找", "Ring Device"),
        Business::Hotspot => tr("热点共享", "Hotspot Sharing"),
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
            self.show_toast(tr("请先登录小米账号", "Sign in to your Xiaomi Account first"), cx);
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
                client.settings().set_identity_plan(generation, profile.mode, next).await
            },
            next.is_none().then(|| tr("已恢复默认身份方案", "Default identity settings restored")),
            tr("保存身份与业务分配失败", "Failed to save identity settings"),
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
            tr("恢复默认", "Restore Default")
        } else {
            tr("默认", "Default")
        };
        let choices = [
            (default_label, None),
            (tr("关闭", "Off"), Some(IdentityPlan::default())),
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
                        .child(tr("副身份", "Secondary")))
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
        div().w_full().flex().flex_col()
            .child(ui_section_label(tr("身份与业务分配", "Service Assignments"), palette))
            .child(assignments)
    }
}
