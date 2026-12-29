//! `设备互联`分页：跨设备流转总开关、剪贴板/通知/投屏流转分项开关、设备类型标识与互传接收目录管理。

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_CAPTION};
use std::path::PathBuf;

use gpui::{div, prelude::*, px, Context};

use super::{layout::card, ControlCenterModal};
use crate::application_api::{Business, DeviceMode, SystemApi};
use crate::gpui_app::components::{
    ui_button, ui_section_label, ui_switch_row, ui_switch_row_enabled, ButtonSize, ButtonVariant,
};
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    pub(super) fn render_control_tab_interconnect(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let flow_enabled = self.snapshot(cx).cross_device_flow_enabled;
        let profile = self.snapshot(cx).device_profile;
        let assigned = |business| profile.identity_plan.owner(profile.mode, business).is_some();
        let clipboard = assigned(Business::Clipboard);
        let notification = assigned(Business::Notification);
        let mirror = assigned(Business::Mirror);
        let save_dir = self.snapshot(cx).mishare_save_dir.clone();
        let save_dir_to_open = PathBuf::from(&save_dir);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(card(palette).child(ui_switch_row(
                "ctrl-cross-device-flow-switch",
                crate::i18n::tr("跨设备流转", "Cross-Device Flow"),
                Some(crate::i18n::tr(
                    "自动发现同一小米账号下的设备并保持连接",
                    "Automatically discover and stay connected to devices on the same Xiaomi Account",
                )),
                flow_enabled,
                true,
                palette,
                cx.listener(|this, _, _, cx| {
                    let next = !this.snapshot(cx).cross_device_flow_enabled;
                    this.update_setting(
                        |snapshot| snapshot.cross_device_flow_enabled = next,
                        move |client| async move {
                            client.settings().set_cross_device_flow_enabled(next).await
                        },
                        Some(if next {
                            crate::i18n::tr("已开启跨设备流转", "Cross-Device Flow enabled")
                        } else {
                            crate::i18n::tr(
                                "已关闭跨设备流转，本地互联服务已暂停",
                                "Cross-Device Flow disabled; local services paused",
                            )
                        }),
                        crate::i18n::tr("保存流转开关失败", "Failed to save flow setting"),
                        cx,
                    );
                }),
            )))
            .child(
                card(palette)
                    .when(clipboard, |card| card.child(ui_switch_row_enabled(
                        "ctrl-clipboard-sync-switch",
                        crate::i18n::tr("同步剪贴板", "Clipboard Sync"),
                        None,
                        self.snapshot(cx).clipboard_sync_enabled,
                        flow_enabled,
                        !notification && !mirror,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).clipboard_sync_enabled;
                            this.update_setting(
                                |snapshot| snapshot.clipboard_sync_enabled = next,
                                move |client| async move {
                                    client.settings().set_clipboard_sync_enabled(next).await
                                },
                                Some(if next {
                                    crate::i18n::tr(
                                        "已开启跨设备剪贴板同步",
                                        "Clipboard Sync enabled",
                                    )
                                } else {
                                    crate::i18n::tr(
                                        "已关闭跨设备剪贴板同步",
                                        "Clipboard Sync disabled",
                                    )
                                }),
                                crate::i18n::tr(
                                    "保存剪贴板同步设置失败",
                                    "Failed to save Clipboard Sync setting",
                                ),
                                cx,
                            );
                        }),
                    )))
                    .when(notification, |card| card.child(ui_switch_row_enabled(
                        "ctrl-notification-relay-switch",
                        crate::i18n::tr("通知流转", "Notification Relay"),
                        None,
                        self.snapshot(cx).notification_relay_enabled,
                        flow_enabled,
                        !mirror,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).notification_relay_enabled;
                            this.update_setting(
                                |snapshot| snapshot.notification_relay_enabled = next,
                                move |client| async move {
                                    client.settings().set_notification_relay_enabled(next).await
                                },
                                Some(if next {
                                    crate::i18n::tr(
                                        "已开启跨设备通知流转",
                                        "Notification Relay enabled",
                                    )
                                } else {
                                    crate::i18n::tr(
                                        "已关闭跨设备通知流转",
                                        "Notification Relay disabled",
                                    )
                                }),
                                crate::i18n::tr(
                                    "保存通知流转设置失败",
                                    "Failed to save Notification Relay setting",
                                ),
                                cx,
                            );
                        }),
                    )))
                    .when(mirror, |card| card.child(ui_switch_row_enabled(
                        "ctrl-mirror-relay-switch",
                        crate::i18n::tr("投屏与应用流转", "Screen Mirroring & App Relay"),
                        None,
                        self.snapshot(cx).mirror_relay_enabled,
                        flow_enabled,
                        true,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).mirror_relay_enabled;
                            this.update_setting(
                                |snapshot| snapshot.mirror_relay_enabled = next,
                                move |client| async move {
                                    client.settings().set_mirror_relay_enabled(next).await
                                },
                                Some(if next {
                                    crate::i18n::tr(
                                        "已开启投屏与应用流转",
                                        "Screen Mirroring & App Relay enabled",
                                    )
                                } else {
                                    crate::i18n::tr(
                                        "已关闭投屏与应用流转",
                                        "Screen Mirroring & App Relay disabled",
                                    )
                                }),
                                crate::i18n::tr(
                                    "保存投屏流转设置失败",
                                    "Failed to save Screen Mirroring setting",
                                ),
                                cx,
                            );
                        }),
                    ))),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label(
                        crate::i18n::tr("设备与接收", "Device & Downloads"),
                        palette,
                    ))
                    .child(
                        card(palette)
                            .child(self.device_mode_row(palette, cx))
                            .when(self.can_show_join_code(cx), |card| {
                                card.child(self.join_code_row(palette, cx))
                            })
                            .child(
                                div()
                                    .w_full()
                                    .py_2()
                                    .min_h(px(46.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(px(FONT_BODY_LG))
                                                    .text_color(palette.text_primary)
                                                    .child(crate::i18n::tr(
                                                        "互传接收目录",
                                                        "MiShare Download Folder",
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(FONT_CAPTION))
                                                    .text_color(palette.text_secondary)
                                                    .child(save_dir),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                ui_button(
                                                    "ctrl-open-save-dir-btn",
                                                    crate::i18n::tr("打开", "Open"),
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) = SystemApi::open_local_path(
                                                        &save_dir_to_open,
                                                    ) {
                                                        let msg = match crate::i18n::current_locale() {
                                                            crate::i18n::Locale::ZhCn => {
                                                                format!("打开目录失败：{err}")
                                                            }
                                                            crate::i18n::Locale::EnUs => {
                                                                format!("Failed to open folder: {err}")
                                                            }
                                                        };
                                                        this.show_toast(msg, cx);
                                                    }
                                                })),
                                            )
                                            .child(
                                                ui_button(
                                                    "ctrl-change-save-dir-btn",
                                                    crate::i18n::tr("更改", "Change"),
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .debug_selector(|| "settings-change-folder".into())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pick_mishare_save_dir(cx);
                                                })),
                                            ),
                                    ),
                            ),
                    ),
            )
            .when(profile.mode != DeviceMode::XiaomiPad, |body| {
                body.child(self.identity_plan_section(profile, palette, cx))
            })
            .child(self.network_preferences(palette, cx))
    }
}
