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
                tr!(connectivity::cross_device_flow),
                Some(tr!(connectivity::auto_discover_hint)),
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
                            tr!(connectivity::cross_device_flow_enabled)
                        } else {
                            tr!(connectivity::continuity_disabled)
                        }),
                        tr!(connectivity::failed_to_save_flow_setting),
                        cx,
                    );
                }),
            )))
            .child(
                card(palette)
                    .when(clipboard, |card| card.child(ui_switch_row_enabled(
                        "ctrl-clipboard-sync-switch",
                        tr!(common::clipboard_sync),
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
                                    tr!(connectivity::clipboard_sync_enabled)
                                } else {
                                    tr!(connectivity::clipboard_sync_disabled)
                                }),
                                tr!(connectivity::clipboard_sync_failed),
                                cx,
                            );
                        }),
                    )))
                    .when(notification, |card| card.child(ui_switch_row_enabled(
                        "ctrl-notification-relay-switch",
                        tr!(common::notification_relay),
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
                                    tr!(connectivity::notification_relay_enabled)
                                } else {
                                    tr!(connectivity::notification_relay_disabled)
                                }),
                                tr!(connectivity::notification_relay_failed),
                                cx,
                            );
                        }),
                    )))
                    .when(mirror, |card| card.child(ui_switch_row_enabled(
                        "ctrl-mirror-relay-switch",
                        tr!(connectivity::screen_mirroring_app_relay),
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
                                    tr!(connectivity::screen_mirroring_app_relay_enabled)
                                } else {
                                    tr!(connectivity::screen_mirroring_app_relay_disabled)
                                }),
                                tr!(connectivity::mirror_settings_failed),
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
                        tr!(connectivity::device_downloads),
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
                                                    .child(tr!(
                                                        connectivity::mishare_download_folder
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
                                                    tr!(common::open),
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) = SystemApi::open_local_path(
                                                        &save_dir_to_open,
                                                    ) {
                                                        let msg =
                                                            tr!(common::open_folder_failed, err);
                                                        this.show_toast(msg, cx);
                                                    }
                                                })),
                                            )
                                            .child(
                                                ui_button(
                                                    "ctrl-change-save-dir-btn",
                                                    tr!(connectivity::change),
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
