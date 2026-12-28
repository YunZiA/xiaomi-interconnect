//! 互传设备卡片。统一为 82px 紧凑横向卡片，常规浏览与拖拽展开共享同一尺寸与排版。

use crate::application_api::DeviceInfo;
use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::components::{
    record_surface, FONT_CAPTION, FONT_TITLE, RECORD_SIDE_PADDING_PX,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::tr;
use gpui::{div, prelude::*, px, svg, Div, ExternalPaths, FontWeight};

pub(super) const CARD_HEIGHT_PX: f32 = 82.0;

fn device_surface(palette: ThemePalette, connected: bool) -> Div {
    record_surface(palette)
        .h(px(CARD_HEIGHT_PX))
        // 拖入高亮的 1px 描边常驻并计入内边距，保证机型图和传输记录同列。
        .px(px(RECORD_SIDE_PADDING_PX - 1.0))
        .border_1()
        .border_color(gpui::transparent_black())
        .when(connected, |card| {
            card.hover(move |style| {
                style
                    .bg(palette.elevated_bg.blend(palette.surface_hover))
                    .border_color(palette.accent.opacity(0.38))
            })
        })
        .flex()
        .items_center()
        .gap_2p5()
}

/// 未发现可投送设备时保持设备区与历史区的位置，设置入口由页面按流转开关决定。
pub(super) fn ui_empty_device_card(
    title: &'static str,
    hint: &'static str,
    palette: ThemePalette,
) -> Div {
    device_surface(palette, false)
        .debug_selector(|| "mishare-no-targets".into())
        .gap_3()
        .child(
            svg()
                .debug_selector(|| "mishare-empty-device-icon".into())
                .path("icons/nav_devices.svg")
                .size(px(32.0))
                .text_color(palette.text_secondary),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_color(palette.text_primary)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(FONT_TITLE))
                        .child(title),
                )
                .child(
                    div()
                        .text_color(palette.text_secondary)
                        .text_size(px(FONT_CAPTION))
                        .child(hint),
                ),
        )
}

/// 每张卡片对应唯一投送目标，采用左机型图、中名称与通道图标、右发送按钮的紧凑横向排版。
pub(super) fn ui_device_card(
    idx: usize,
    device: &DeviceInfo,
    action: Div,
    scale_factor: f32,
    palette: ThemePalette,
) -> Div {
    let connected = device.connected();
    device_surface(palette, connected)
        .debug_selector(|| format!("device-card-{idx}"))
        .group("mishare-device")
        .when(connected, |card| card.cursor_pointer())
        .when(!connected, |card| card.cursor_default())
        .child(target_image(idx, device, 46.0, scale_factor, connected))
        .child(ui_device_info(idx, device, connected, palette))
        .child(
            div()
                .flex_shrink_0()
                .when(connected, |el| {
                    el.cursor_pointer()
                        .group_drag_over::<ExternalPaths>("mishare-device", |s| s.opacity(0.0))
                })
                .when(!connected, |el| el.cursor_default())
                .child(action),
        )
}

/// 拖拽展开全部设备时整张卡片接收拖放，省去右侧发送按钮但保持同一高度与排版。
pub(super) fn ui_device_drop_card(
    idx: usize,
    device: &DeviceInfo,
    scale_factor: f32,
    palette: ThemePalette,
) -> Div {
    let connected = device.connected();
    device_surface(palette, connected)
        .debug_selector(|| format!("device-card-{idx}"))
        .group("mishare-device")
        .when(connected, |card| card.cursor_pointer())
        .when(!connected, |card| card.cursor_default())
        .child(target_image(idx, device, 46.0, scale_factor, connected))
        .child(ui_device_info(idx, device, connected, palette))
}

fn target_image(idx: usize, device: &DeviceInfo, side: f32, scale: f32, connected: bool) -> Div {
    div()
        .debug_selector(|| format!("mishare-image-{idx}"))
        .size(px(side))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .when(!connected, |image| image.opacity(0.45))
        .child(device_model_image_sized(device, side, side, scale))
}

/// 名称与状态独立截断；外部文件拖到卡片上时，副标题位置原位替换为橙色「松开发送」提示。
fn ui_device_info(idx: usize, device: &DeviceInfo, connected: bool, palette: ThemePalette) -> Div {
    let show_wifi = connected && device.has_wlan();
    let show_ble = connected && device.has_ble();
    let status = div()
        .debug_selector(|| format!("device-subtitle-{idx}"))
        .h(px(18.0))
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(FONT_CAPTION))
        .line_height(px(18.0))
        .text_color(if connected {
            palette.device_connection
        } else {
            palette.text_muted
        })
        .when(show_wifi || show_ble, |row| {
            row.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .flex_shrink_0()
                    .when(show_wifi, |icons| {
                        icons.child(
                            svg()
                                .path("icons/wifi.svg")
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(palette.device_connection),
                        )
                    })
                    .when(show_ble, |icons| {
                        icons.child(
                            svg()
                                .path("icons/bluetooth.svg")
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(palette.device_connection),
                        )
                    }),
            )
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(if connected {
                    tr("已连接", "Connected")
                } else {
                    tr("未连接", "Disconnected")
                }),
        );
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .debug_selector(|| format!("device-name-{idx}"))
                .truncate()
                .text_size(px(FONT_TITLE))
                .line_height(px(21.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if connected {
                    palette.text_primary
                } else {
                    palette.text_secondary
                })
                .child(device.display_name().to_owned()),
        )
        .child(if connected {
            with_drop_prompt(status, drop_prompt(idx, palette).inset_0())
        } else {
            status
        })
}

/// 保留原内容占位，拖入悬停时在副标题处原位切换，避免卡片尺寸抖动。
fn with_drop_prompt(content: Div, prompt: Div) -> Div {
    div()
        .relative()
        .child(
            content
                .cursor_pointer()
                .group_drag_over::<ExternalPaths>("mishare-device", |s| s.opacity(0.0)),
        )
        .child(
            prompt
                .absolute()
                .cursor_pointer()
                .opacity(0.0)
                .group_drag_over::<ExternalPaths>("mishare-device", |s| s.opacity(1.0)),
        )
}

fn drop_prompt(idx: usize, palette: ThemePalette) -> Div {
    div()
        .debug_selector(|| format!("mishare-drop-prompt-{idx}"))
        .flex()
        .items_center()
        .gap_1()
        .text_color(palette.drop_label)
        .text_size(px(FONT_CAPTION))
        .line_height(px(18.0))
        .font_weight(FontWeight::MEDIUM)
        .child(
            svg()
                .path("icons/file_send.svg")
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(if palette.is_dark {
                    palette.drop_label
                } else {
                    palette.drop_tint
                }),
        )
        .child(tr("松开发送", "Drop to send"))
}
