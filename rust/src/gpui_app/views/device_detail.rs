use gpui::{Context, IntoElement, ParentElement, Styled, div, prelude::*, px, rgb};

use crate::gpui_app::backend::ClipboardItemView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, ui_button, ui_channel_badge, ui_kv_row, ui_screen_state_badge,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, device_model_image_sized, scroll_view};

impl InterconnectWorkspace {
    pub(crate) fn render_device_detail_subpage(
        &self,
        device_id: &str,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(device) = self
            .snapshot
            .devices
            .iter()
            .find(|d| d.id == device_id)
            .cloned()
        else {
            return div()
                .p_8()
                .text_color(palette.text_secondary)
                .child("该设备当前已离线或不在发现列表中")
                .into_any_element();
        };

        let connected = device.connected();
        let dev_id_send = device.id.clone();
        let dev_id_ring = device.id.clone();
        let dev_name_ring = device.name.clone();
        let is_ringing_this = self.snapshot.ringfind_active
            && self.ringing_device_id.as_deref() == Some(device.id.as_str());
        let caps = device.effective_capabilities();
        let scale_factor = self.window_scale_factor;
        let device_history: Vec<ClipboardItemView> = self
            .snapshot
            .history
            .iter()
            .filter(|item| {
                if !item.is_across_devices {
                    return false;
                }
                if !device.id.is_empty()
                    && item
                        .source_device_id
                        .as_deref()
                        .is_some_and(|sid| sid.eq_ignore_ascii_case(&device.id))
                {
                    return true;
                }
                item.source_device_name.as_deref() == Some(device.name.as_str())
            })
            .cloned()
            .collect();

        let ip_display = if device.ip_addresses.is_empty() {
            "未通过局域网连接（当前使用蓝牙）".to_owned()
        } else {
            device.ip_addresses.join(", ")
        };

        scroll_view(
            "device-detail-scroll",
            div()
                .w_full()
                .px_12()
                .pt_5()
                .pb_8()
                .gap_4()
                // Top Hero Card with device image, badges, and MiShare Send button
                .child(
                    div()
                        .w_full()
                        .px_5()
                        .py_4()
                        .rounded(px(12.0))
                        .bg(palette.surface)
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
                                .items_center()
                                .gap_4()
                                .child(device_model_image_sized(
                                    &device,
                                    44.0,
                                    66.0,
                                    scale_factor,
                                ))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .flex()
                                        .flex_col()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .w_full()
                                                .overflow_hidden()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .truncate()
                                                        .text_size(px(16.0))
                                                        .font_weight(gpui::FontWeight::BOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(device.name.clone()),
                                                )
                                                .child(ui_channel_badge(
                                                    device.channel_label(),
                                                    palette,
                                                ))
                                                .when_some(
                                                    device.screen_state_label(),
                                                    |el, (scr_lbl, is_on)| {
                                                        el.child(ui_screen_state_badge(
                                                            scr_lbl, is_on, palette,
                                                        ))
                                                    },
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(px(12.5))
                                                .text_color(palette.text_secondary)
                                                .child(
                                                    device
                                                        .model_display_label()
                                                        .unwrap_or_else(|| {
                                                            device.category_label().to_string()
                                                        }),
                                                ),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    ui_button(
                                        "dev-detail-ring-btn",
                                        if is_ringing_this {
                                            "停止响铃"
                                        } else {
                                            "响铃查找"
                                        },
                                        if is_ringing_this {
                                            ButtonVariant::DangerTint
                                        } else {
                                            ButtonVariant::AccentTint
                                        },
                                        ButtonSize::Lg,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_device_ring(
                                            dev_id_ring.clone(),
                                            dev_name_ring.clone(),
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-send-file-btn",
                                        "发送文件",
                                        ButtonVariant::AccentTint,
                                        ButtonSize::Lg,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected_mishare_device_id =
                                            Some(dev_id_send.clone());
                                        this.pick_and_send_files(Some(dev_id_send.clone()), cx);
                                    })),
                                ),
                        ),
                )
                // Active Interconnect Capabilities Card
                .when(!caps.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .p_4()
                            .rounded(px(10.0))
                            .bg(palette.surface)
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_secondary)
                                    .child("已就绪跨端互联能力"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(caps.iter().map(|cap| {
                                        div()
                                            .px_2p5()
                                            .py_1()
                                            .rounded(px(6.0))
                                            .bg(palette.surface_subtle)
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .w(px(6.0))
                                                    .h(px(6.0))
                                                    .rounded_full()
                                                    .bg(rgb(0x28CD41)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(palette.text_primary)
                                                    .child(cap.clone()),
                                            )
                                    })),
                            ),
                    )
                })
                // Connection Parameters Card
                .child(
                    div()
                        .w_full()
                        .p_4()
                        .rounded(px(10.0))
                        .bg(palette.surface)
                        .flex()
                        .flex_col()
                        .child(self.render_kv_row(
                            "设备类型",
                            device.category_label(),
                            palette,
                            false,
                        ))
                        .when_some(device.model_display_label(), |el, model_lbl| {
                            el.child(self.render_kv_row("设备型号", &model_lbl, palette, false))
                        })
                        .when_some(device.screen_state_label(), |el, (scr_lbl, _)| {
                            el.child(self.render_kv_row("屏幕状态", scr_lbl, palette, false))
                        })
                        .when(!device.ssid.is_empty(), |el| {
                            el.child(self.render_kv_row(
                                "无线网络 (SSID)",
                                &device.ssid,
                                palette,
                                false,
                            ))
                        })
                        .when(!device.lyra_version.is_empty(), |el| {
                            el.child(self.render_kv_row(
                                "互联协议版本",
                                &format!("Xiaomi Continuity {}", device.lyra_version),
                                palette,
                                false,
                            ))
                        })
                        .child(self.render_kv_row(
                            "协同状态",
                            if connected {
                                "双向剪贴板与隔空互传已就绪"
                            } else {
                                "正在尝试建立连接"
                            },
                            palette,
                            false,
                        ))
                        .child(self.render_kv_row(
                            "连接通道",
                            device.channel_detail_label(),
                            palette,
                            false,
                        ))
                        .child(self.render_kv_row("局域网地址", &ip_display, palette, false))
                        .child(self.render_kv_row(
                            "设备标识",
                            if device.id.is_empty() {
                                "未知"
                            } else {
                                &device.id
                            },
                            palette,
                            true,
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .pt_2()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(palette.text_secondary)
                        .child(format!(
                            "来自该设备的剪贴板记录 ({})",
                            device_history.len()
                        )),
                )
                .children(
                    device_history
                        .into_iter()
                        .map(|item| self.render_resources_clipboard_row(item, palette, cx)),
                ),
        )
        .into_any_element()
    }

    pub(crate) fn render_kv_row(
        &self,
        label: &str,
        value: &str,
        palette: ThemePalette,
        last: bool,
    ) -> impl IntoElement {
        ui_kv_row(label, value, palette, last)
    }
}
