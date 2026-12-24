//! 熄屏时保留设备轮廓，用黑屏区分仍在线的设备。未知状态沿用机型图。

use gpui::{div, linear_color_stop, linear_gradient, prelude::*, px, Div};

use crate::application_api::DeviceInfo;
use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::theme::ThemePalette;

pub(super) fn device(
    idx: usize,
    device: &DeviceInfo,
    side: f32,
    scale: f32,
    palette: ThemePalette,
) -> Div {
    let frame = div().size(px(side)).flex().items_center().justify_center();
    if !matches!(device.screen_state_label(), Some((_, false))) {
        return frame
            .when(!device.connected(), |image| image.opacity(0.5))
            .child(device_model_image_sized(device, side, side, scale));
    }

    // 机型图没有可用的屏幕边界信息，避免直接在图片上盖一个与边框错位的黑色矩形。
    let tablet = device.is_tablet();
    let computer = device.is_pc();
    let (width, height) = if tablet || computer {
        (side, side * 0.66)
    } else {
        (side * 0.49, side)
    };
    let short = width.min(height);
    let edge = gpui::black().blend(gpui::white().opacity(0.3));
    let glass = gpui::black().blend(palette.accent_solid.opacity(0.12));
    frame
        .flex_col()
        .child(
            div()
                .debug_selector(|| format!("device-sleep-{idx}"))
                .w(px(width))
                .h(px(height))
                .rounded(px(short * if tablet || computer { 0.1 } else { 0.18 }))
                .border_1()
                .border_color(edge)
                .bg(linear_gradient(
                    150.,
                    linear_color_stop(glass.blend(gpui::white().opacity(0.16)), 0.0),
                    linear_color_stop(glass, 0.72),
                )),
        )
        .when(computer, |frame| {
            frame.child(div().w_full().h(px(2.)).rounded_full().bg(edge))
        })
}
