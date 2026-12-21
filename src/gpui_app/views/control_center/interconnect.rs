//! `设备互联`分页：跨设备流转总开关、剪贴板/通知/投屏流转分项开关、设备类型标识与互传接收目录管理。

use crate::gpui_app::components::tokens::{FONT_CAPTION_COMPACT, FONT_MD};
use std::path::PathBuf;

use gpui::{Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, px};

use super::ControlCenterModal;
use crate::gpui_app::backend::DaemonClient;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, ui_button, ui_grouped_card, ui_section_label, ui_switch_row,
    ui_switch_row_enabled,
};
use crate::gpui_app::theme::ThemePalette;

impl ControlCenterModal {
    /// 渲染`设备互联`设置页。
    pub(super) fn render_control_tab_interconnect(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let flow_enabled = self.snapshot(cx).cross_device_flow_enabled;
        let save_dir = self.snapshot(cx).mishare_save_dir.clone();
        let save_dir_to_open = PathBuf::from(&save_dir);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                ui_grouped_card(palette).child(ui_switch_row(
                    "ctrl-cross-device-flow-switch",
                    "跨设备流转",
                    Some("自动发现同账号设备并保持后台连接"),
                    flow_enabled,
                    true,
                    palette,
                    cx.listener(|this, _, _, cx| {
                        let next = !this.snapshot(cx).cross_device_flow_enabled;
                        this.update_setting(
                            |snapshot| {
                                snapshot.cross_device_flow_enabled = next;
                                if !next {
                                    snapshot.service_running = false;
                                    snapshot.transport_ready = false;
                                    snapshot.connected_device_count = 0;
                                    snapshot.devices.clear();
                                    snapshot.mirror_active = false;
                                    snapshot.mirror_device = None;
                                    snapshot.mirror_devices.clear();
                                }
                            },
                            move |client| client.set_cross_device_flow_enabled(next),
                            Some(if next { "已开启跨设备流转" } else { "已关闭跨设备流转，本地互联服务已暂停" }),
                            "保存流转开关失败", cx,
                        );
                    }),
                )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label("流转能力", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(ui_switch_row_enabled(
                                "ctrl-clipboard-sync-switch",
                                "跨设备剪贴板同步",
                                None,
                                self.snapshot(cx).clipboard_sync_enabled,
                                flow_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).clipboard_sync_enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.clipboard_sync_enabled = next,
                                        move |client| client.set_clipboard_sync_enabled(next),
                                        Some(if next { "已开启跨设备剪贴板同步" } else { "已关闭跨设备剪贴板同步" }),
                                        "保存剪贴板同步设置失败", cx,
                                    );
                                }),
                            ))
                            .child(ui_switch_row_enabled(
                                "ctrl-notification-relay-switch",
                                "跨设备通知流转",
                                None,
                                self.snapshot(cx).notification_relay_enabled,
                                flow_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).notification_relay_enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.notification_relay_enabled = next,
                                        move |client| client.set_notification_relay_enabled(next),
                                        Some(if next { "已开启跨设备通知流转" } else { "已关闭跨设备通知流转" }),
                                        "保存通知流转设置失败", cx,
                                    );
                                }),
                            ))
                            .child(ui_switch_row_enabled(
                                "ctrl-mirror-relay-switch",
                                "投屏与应用流转",
                                None,
                                self.snapshot(cx).mirror_relay_enabled,
                                flow_enabled,
                                true,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).mirror_relay_enabled;
                                    this.update_setting(
                                        |snapshot| {
                                            snapshot.mirror_relay_enabled = next;
                                            if !next {
                                                snapshot.mirror_active = false;
                                                snapshot.mirror_device = None;
                                                snapshot.mirror_devices.clear();
                                            }
                                        },
                                        move |client| client.set_mirror_relay_enabled(next),
                                        Some(if next { "已开启投屏与应用流转" } else { "已关闭投屏与应用流转" }),
                                        "保存投屏流转设置失败", cx,
                                    );
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label("设备与接收", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(ui_switch_row_enabled(
                                "ctrl-interconnect-spoof-pad-switch",
                                "对外显示为平板",
                                Some("开启后支持手机通知直推"),
                                self.snapshot(cx).spoof_as_pad,
                                flow_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    this.toggle_spoof_as_pad(cx);
                                }),
                            ))
                            .child(
                                div()
                                    .w_full()
                                    .py_2p5()
                                    .min_h(px(46.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(px(FONT_MD))
                                                    .text_color(palette.text_primary)
                                                    .child("互传接收目录"),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(FONT_CAPTION_COMPACT))
                                                    .text_color(palette.text_muted)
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
                                                    "打开",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) =
                                                        DaemonClient::open_local_path(
                                                            &save_dir_to_open,
                                                        )
                                                    {
                                                        this.show_toast(
                                                            format!("打开目录失败：{err}"),
                                                            cx,
                                                        );
                                                    }
                                                })),
                                            )
                                            .child(
                                                ui_button(
                                                    "ctrl-change-save-dir-btn",
                                                    "更改",
                                                    ButtonVariant::AccentTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.pick_mishare_save_dir(cx);
                                                })),
                                            ),
                                    ),
                            ),
                    ),
            )
    }
}
