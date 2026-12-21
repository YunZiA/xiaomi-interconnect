//! 设备列表的单行布局。屏幕状态随设备名显示，连接说明和右侧动作各自独立。

use gpui::{
    div, prelude::*, px, svg, Context, Div, FontWeight, InteractiveElement, ParentElement,
    Stateful, StatefulInteractiveElement, Styled,
};

use super::InterconnectView;
use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::backend::SyncDeviceView;
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_DEVICE_NAME,
    RADIUS_CARD_LG,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;

fn screen_indicator(on: bool, palette: ThemePalette) -> Div {
    let dot = div().size(px(6.5)).flex_shrink_0().rounded_full();
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(5.0))
        .whitespace_nowrap()
        .text_size(px(FONT_CAPTION_COMPACT))
        .text_color(palette.text_secondary)
        .child(if on {
            dot.bg(palette.accent)
        } else {
            dot.border_1().border_color(palette.offline_dot)
        })
        .child(if on { "亮屏" } else { "息屏" })
}

fn device_info(idx: usize, device: &SyncDeviceView, palette: ThemePalette) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(12.0))
                // 名称只占实际所需宽度，长名称优先截断，状态始终紧跟名称。
                .child(
                    div()
                        .debug_selector(|| format!("device-name-{idx}"))
                        .min_w_0()
                        .truncate()
                        .text_size(px(FONT_DEVICE_NAME))
                        .line_height(px(21.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(device.name.clone()),
                )
                .when_some(device.screen_state_label(), |row, (_, on)| {
                    row.child(
                        screen_indicator(on, palette)
                            .debug_selector(|| format!("device-screen-{idx}")),
                    )
                }),
        )
        .child(
            div()
                .truncate()
                .text_size(px(FONT_CAPTION))
                .line_height(px(16.0))
                .text_color(palette.device_connection)
                .child(device.status_label()),
        )
}

impl InterconnectView {
    pub(super) fn render_device_row(
        &self,
        idx: usize,
        device: &SyncDeviceView,
        compact: bool,
        scale_factor: f32,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = device.id.clone();
        div()
            .id(("find-dev-card", idx))
            .debug_selector(|| format!("device-card-{idx}"))
            .w_full()
            .h(px(96.0))
            .flex_shrink_0()
            .px(px(if compact { 14.0 } else { 19.0 }))
            .rounded(px(RADIUS_CARD_LG))
            .bg(palette.card_bg)
            .cursor_pointer()
            .hover(move |s| s.bg(palette.surface_hover))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(PageEvent::OpenDeviceDetail(id.clone()));
            }))
            .flex()
            .items_center()
            .gap(px(if compact { 12.0 } else { 17.0 }))
            .child(device_model_image_sized(device, 60.0, 62.0, scale_factor))
            .child(device_info(idx, device, palette))
            .child(self.render_device_actions(idx, device, compact, palette, cx))
    }

    fn render_device_actions(
        &self,
        idx: usize,
        device: &SyncDeviceView,
        compact: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let snapshot = self.snapshot(cx);
        let ringing = snapshot
            .ringfind_operations
            .iter()
            .any(|op| op.target.eq_ignore_ascii_case(&device.id) && op.wants_ringing());
        let mirroring = snapshot.is_device_mirroring(&device.id, &device.ip_addresses);
        let hotspot = snapshot
            .hotspot_for_device(&device.id)
            .is_some_and(|state| state.is_active_or_opening())
            || self.runtime.read(cx).hotspot_target_device_id() == Some(device.id.as_str());

        // 热点开启时会多出一个停止按钮，收紧内边距，预留连接说明的空间。
        let tight = compact || hotspot;
        let button = |key: &'static str, label: &'static str, variant: ButtonVariant| {
            ui_button((key, idx), label, variant, ButtonSize::Sm, palette)
                .px(px(if tight { 11.0 } else { 17.0 }))
                .when(variant == ButtonVariant::Subtle, |b| {
                    b.text_color(palette.text_primary)
                })
        };
        let mirror_id = device.id.clone();
        let mirror_name = device.name.clone();
        let mirror_ip = device.ip_addresses.first().cloned();
        let send_id = device.id.clone();
        let ring_id = device.id.clone();
        let ring_name = device.name.clone();
        div()
            .debug_selector(|| format!("device-actions-{idx}"))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(if tight { 6.0 } else { 8.0 }))
            .child(
                button(
                    "find-dev-mirror-btn",
                    if mirroring { "停止投屏" } else { "投屏" },
                    if mirroring {
                        ButtonVariant::DangerTint
                    } else {
                        ButtonVariant::AccentTint
                    },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_device_mirror(
                        mirror_id.clone(),
                        mirror_name.clone(),
                        mirror_ip.clone(),
                        cx,
                    );
                })),
            )
            .when(hotspot, |row| {
                let id = device.id.clone();
                let name = device.name.clone();
                row.child(
                    button(
                        "find-dev-hotspot-btn",
                        "关闭热点",
                        ButtonVariant::DangerTint,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_device_hotspot(id.clone(), name.clone(), cx);
                    })),
                )
            })
            .child(
                button("find-dev-send-btn", "传文件", ButtonVariant::Subtle)
                    .debug_selector(|| format!("device-send-{idx}"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(PageEvent::SendFiles(Some(send_id.clone())));
                    })),
            )
            .child(
                button(
                    "find-dev-ring-btn",
                    if ringing { "停止响铃" } else { "响铃" },
                    if ringing {
                        ButtonVariant::DangerTint
                    } else {
                        ButtonVariant::Subtle
                    },
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_device_ring(ring_id.clone(), ring_name.clone(), cx);
                })),
            )
            .child(
                svg()
                    .path("icons/chevron_right.svg")
                    .ml(px(if tight { 3.0 } else { 10.0 }))
                    .size(px(14.0))
                    .text_color(palette.offline_dot),
            )
    }
}
