//! `设备互联`主视图：极简多设备卡片列表，保留高频直达动作并将低频控制下沉至详情页。

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    div, prelude::*, px, svg,
};

use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, card_bg as comp_card_bg, ui_button, ui_empty_state_card,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    ControlTab, InlineSubpage, InterconnectWorkspace, MainViewMode, device_model_image_element,
    scroll_view,
};

impl InterconnectWorkspace {
    pub(crate) fn render_find_device_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let scale_factor = self.window_scale_factor;
        let compact = self.window_width < 880.0;
        let flow_disabled = !self.snapshot.cross_device_flow_enabled;

        scroll_view(
            "find-device-scroll",
            div()
                .w_full()
                .px(if compact { px(20.0) } else { px(28.0) })
                .pt_2()
                .pb_6()
                .gap_2p5()
                .when(flow_disabled, |el| {
                    el.child(
                        div()
                            .w_full()
                            .px_3p5()
                            .py_2()
                            .rounded(px(10.0))
                            .bg(palette.warning_bg)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.0))
                                    .text_color(palette.warning)
                                    .child("跨设备流转已关闭，本地设备发现与互联服务已暂停"),
                            )
                            .child(
                                ui_button(
                                    "find-dev-open-flow-settings-btn",
                                    "设置",
                                    ButtonVariant::Subtle,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.control_tab = ControlTab::Interconnect;
                                    this.view_mode = MainViewMode::Settings;
                                    window.focus(&this.focus_handle, cx);
                                    cx.notify();
                                })),
                            ),
                    )
                })
                .when(self.snapshot.devices.is_empty(), |el| {
                    el.child(ui_empty_state_card(
                        if flow_disabled {
                            "跨设备流转已关闭"
                        } else {
                            "未发现设备"
                        },
                        if flow_disabled {
                            "在「设置 → 设备互联」中开启后将自动发现同账号设备"
                        } else {
                            "请确认登录同一小米账号并开启蓝牙与 Wi-Fi"
                        },
                        false,
                        palette,
                    ))
                })
                .children(
                    self.snapshot.devices.iter().enumerate().map(|(idx, dev)| {
                        let dev_id = dev.id.clone();
                        let dev_id_ring = dev.id.clone();
                        let dev_name_ring = dev.name.clone();
                        let dev_id_mirror = dev.id.clone();
                        let dev_name_mirror = dev.name.clone();
                        let dev_ip_mirror = dev.ip_addresses.first().cloned();
                        let dev_id_send = dev.id.clone();
                        let dev_id_hotspot = dev.id.clone();
                        let dev_name_hotspot = dev.name.clone();

                        let is_ringing_this = self.snapshot.ringfind_active
                            && self.ringing_device_id.as_deref() == Some(dev.id.as_str());
                        let is_mirroring_this =
                            self.is_device_mirroring(&dev.id, &dev.ip_addresses);
                        let is_hotspot_active = self
                            .snapshot
                            .hotspot_for_device(&dev.id)
                            .is_some_and(|h| h.is_active_or_opening())
                            || self.hotspot_target_device_id.as_deref() == Some(dev.id.as_str());

                        let status_line = match dev.screen_state_label() {
                            Some((scr_lbl, _)) => format!("{}  ·  {}", dev.channel_label(), scr_lbl),
                            None => dev.channel_label().to_string(),
                        };
                        let dot_color = if dev.connected() {
                            palette.connected
                        } else {
                            palette.text_muted
                        };

                        div()
                            .id(("find-dev-card", idx))
                            .w_full()
                            .px(if compact { px(14.0) } else { px(18.0) })
                            .py_3()
                            .rounded(px(12.0))
                            .bg(card_bg)
                            .overflow_hidden()
                            .cursor_pointer()
                            .hover(move |s| s.bg(palette.surface_hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.subpage = Some(InlineSubpage::DeviceDetail(dev_id.clone()));
                                cx.notify();
                            }))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(if compact { px(10.0) } else { px(14.0) })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .gap(if compact { px(10.0) } else { px(14.0) })
                                    .child(device_model_image_element(dev, scale_factor))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(14.5))
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(palette.text_primary)
                                                    .child(dev.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .child(
                                                        div()
                                                            .w(px(6.5))
                                                            .h(px(6.5))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .bg(dot_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(12.0))
                                                            .text_color(palette.text_secondary)
                                                            .child(status_line),
                                                    ),
                                            ),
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
                                            ("find-dev-mirror-btn", idx),
                                            if is_mirroring_this {
                                                "停止投屏"
                                            } else {
                                                "投屏"
                                            },
                                            if is_mirroring_this {
                                                ButtonVariant::DangerTint
                                            } else {
                                                ButtonVariant::AccentTint
                                            },
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_device_mirror(
                                                dev_id_mirror.clone(),
                                                dev_name_mirror.clone(),
                                                dev_ip_mirror.clone(),
                                                cx,
                                            );
                                        })),
                                    )
                                    .when(is_hotspot_active, |row| {
                                        row.child(
                                            ui_button(
                                                ("find-dev-hotspot-btn", idx),
                                                "关闭热点",
                                                ButtonVariant::DangerTint,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_device_hotspot(
                                                    dev_id_hotspot.clone(),
                                                    dev_name_hotspot.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        ui_button(
                                            ("find-dev-send-btn", idx),
                                            "传文件",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.selected_mishare_device_id =
                                                Some(dev_id_send.clone());
                                            this.pick_and_send_files(
                                                Some(dev_id_send.clone()),
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        ui_button(
                                            ("find-dev-ring-btn", idx),
                                            if is_ringing_this {
                                                "停止响铃"
                                            } else {
                                                "响铃"
                                            },
                                            if is_ringing_this {
                                                ButtonVariant::DangerTint
                                            } else {
                                                ButtonVariant::Subtle
                                            },
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_device_ring(
                                                dev_id_ring.clone(),
                                                dev_name_ring.clone(),
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        div()
                                            .pl_1()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                svg()
                                                    .path("icons/chevron_right.svg")
                                                    .size(px(15.0))
                                                    .text_color(palette.text_muted),
                                            ),
                                    ),
                            )
                    }),
                ),
        )
    }
}
