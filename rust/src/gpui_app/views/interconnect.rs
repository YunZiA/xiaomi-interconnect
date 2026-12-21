use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    div, prelude::*, px,
};

use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, card_bg as comp_card_bg, ui_button, ui_channel_badge,
    ui_empty_state_card, ui_screen_state_badge,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{
    InlineSubpage, InterconnectWorkspace, device_model_image_element, scroll_view,
};

impl InterconnectWorkspace {
    /// `设备互联` View (`SidebarNavItem::Interconnect`):
    /// Displays connected same-account Xiaomi devices with real-time screen state and capability tags.
    pub(crate) fn render_find_device_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let scale_factor = self.window_scale_factor;
        scroll_view(
            "find-device-scroll",
            div()
                .w_full()
                .px_12()
                .pt_5()
                .pb_8()
                .gap_3()
                .when(self.snapshot.devices.is_empty(), |el| {
                    el.child(ui_empty_state_card(
                        "暂无已连接的同账号小米设备",
                        "请确认手机与电脑登录同一小米账号，并保持蓝牙与局域网开启",
                        false,
                        palette,
                    ))
                })
                .children(
                    self.snapshot.devices.iter().enumerate().map(|(idx, dev)| {
                        let dev_id = dev.id.clone();
                        let dev_id_btn = dev.id.clone();
                        let dev_id_ring = dev.id.clone();
                        let dev_name_ring = dev.name.clone();
                        let is_ringing_this = self.snapshot.ringfind_active
                            && self.ringing_device_id.as_deref() == Some(dev.id.as_str());
                        let caps = dev.effective_capabilities();
                        let cap_summary = if !caps.is_empty() {
                            caps.into_iter().take(5).collect::<Vec<_>>().join(" · ")
                        } else {
                            dev.status_label()
                        };

                        div()
                            .id(("find-dev-card", idx))
                            .w_full()
                            .px_5()
                            .py_3p5()
                            .rounded(px(12.0))
                            .bg(card_bg)
                            .overflow_hidden()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.subpage = Some(InlineSubpage::DeviceDetail(dev_id.clone()));
                                cx.notify();
                            }))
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
                                                    .w_full()
                                                    .overflow_hidden()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_size(px(15.0))
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(palette.text_primary)
                                                            .child(dev.name.clone()),
                                                    )
                                                    .child(ui_channel_badge(
                                                        dev.channel_label(),
                                                        palette,
                                                    ))
                                                    .when_some(
                                                        dev.screen_state_label(),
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
                                                    .text_size(px(12.0))
                                                    .text_color(palette.text_secondary)
                                                    .child(cap_summary),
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
                                            ("find-dev-ring-btn", idx),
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
                                            ButtonSize::Md,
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
                                        ui_button(
                                            ("find-dev-detail-btn", idx),
                                            "详情",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.subpage = Some(InlineSubpage::DeviceDetail(
                                                dev_id_btn.clone(),
                                            ));
                                            cx.notify();
                                        })),
                                    ),
                            )
                    }),
                ),
        )
    }
}
