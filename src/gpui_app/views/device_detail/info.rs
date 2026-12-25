//! 设备信息由工作台在整窗遮罩上绘制，正文独立滚动，避免长名称或多条地址挤出关闭按钮。

use gpui::{div, prelude::*, px, App, Div, FontWeight, Role, Stateful};

use super::{DeviceInfo, InterconnectView, ThemePalette};
use crate::gpui_app::components::{
    ui_icon_button, ui_popover_backdrop, ui_popover_surface, FONT_MD, RADIUS_DIALOG,
};

impl InterconnectView {
    /// 弹窗仅展示当前详情对应的最新快照，不保留离线前的网络和屏幕读数。
    pub(crate) fn device_info_modal(
        &self,
        palette: ThemePalette,
        cx: &App,
        close: impl Fn(&mut App) + Clone + 'static,
    ) -> Option<Stateful<Div>> {
        let snapshot = self.snapshot(cx);
        let device = self.detail_device(&snapshot)?;
        let dismiss = close.clone();
        let header = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .pl_5()
            .pr_4()
            .pt_4()
            .pb_2()
            .text_size(px(17.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text_primary)
            .child("设备信息")
            .child(
                ui_icon_button(
                    "dev-detail-info-close",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .debug_selector(|| "dev-detail-info-close".into())
                .role(Role::Button)
                .aria_label("关闭设备信息")
                .rounded_full()
                .on_click(move |_, _, cx| close(cx)),
            );
        Some(
            ui_popover_backdrop("dev-detail-info-backdrop", move |_, cx| dismiss(cx))
                .debug_selector(|| "dev-detail-info-backdrop".into())
                .bg(palette.scrim_light)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui_popover_surface("dev-detail-info", palette)
                        .debug_selector(|| "dev-detail-info".into())
                        .role(Role::Dialog)
                        .aria_label("设备信息")
                        .w(px(376.0))
                        .rounded(px(RADIUS_DIALOG))
                        .pb_3()
                        .child(header)
                        .child(info_fields(device, palette)),
                ),
        )
    }
}

fn info_fields(device: &DeviceInfo, palette: ThemePalette) -> Stateful<Div> {
    let network = device.connected() && device.has_wlan();
    let field = |name: &'static str, value: String| {
        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_start()
            .gap_4()
            .py_2()
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(palette.text_secondary)
                    .child(name),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_right()
                    .text_color(palette.text_primary)
                    .child(value),
            )
    };
    div()
        .id("dev-detail-info-fields")
        .debug_selector(|| "dev-detail-info-fields".into())
        .w_full()
        .max_h(px(336.0))
        .overflow_y_scroll()
        .px_5()
        .flex()
        .flex_col()
        .text_size(px(FONT_MD))
        .line_height(px(20.0))
        .child(field("设备名称", device.name.clone()))
        .when_some(device.battery.filter(|_| device.connected() || device.battery_from_cloud), |info, level| {
            let source = if device.battery_from_cloud { "云端上报" } else { "本地同步" };
            let time = device.battery_updated_ms
                .map(|ts| crate::gpui_app::views::micloud::format_timestamp_ms(ts as i64))
                .unwrap_or_else(|| "时间未知".into());
            let charging = match device.battery_charging {
                Some(true) => " · 充电中",
                Some(false) => " · 未充电",
                None => "",
            };
            info.child(field("电量", format!("{level}%{charging}")))
                .child(field("更新时间", format!("{source} · {time}")))
        })
        .when_some(device.model_display_label(), |info, model| {
            info.child(field("设备型号", model))
        })
        .when_some(device.screen_state_label(), |info, (screen, _)| {
            info.child(
                field("屏幕状态", screen.into()).debug_selector(|| "dev-detail-screen".into()),
            )
        })
        .child(field(
            if device.connected() {
                "连接方式"
            } else {
                "连接状态"
            },
            device.channel_label().into(),
        ))
        .when(network && !device.ssid.is_empty(), |info| {
            info.child(
                field("Wi-Fi", device.ssid.clone()).debug_selector(|| "dev-detail-ssid".into()),
            )
        })
        .when(network && !device.ip_addresses.is_empty(), |info| {
            info.child(
                field("IP 地址", device.ip_addresses.join("、"))
                    .debug_selector(|| "dev-detail-ip".into()),
            )
        })
}
