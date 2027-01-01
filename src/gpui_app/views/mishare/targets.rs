//! 互传设备卡片。普通浏览与拖入展开共用同一套按设备 ID 投送的处理逻辑。

use super::device_card::{
    ui_device_card, ui_device_drop_card, ui_empty_device_card, CARD_HEIGHT_PX,
};
use super::{reveal::TargetGrid, MiShareView};
use crate::application_api::{AppSnapshot, Business, DeviceMode, MiShareSendMode};
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, FONT_BODY_COMPACT, FONT_CAPTION,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{available_owner, PageEvent};
use crate::gpui_app::workspace::ControlTab;
use gpui::{
    div, prelude::*, px, svg, Context, Div, ExternalPaths, FontWeight, Role, StyleRefinement,
};

impl MiShareView {
    pub(super) fn targets(
        &self,
        snapshot: &AppSnapshot,
        targets: &TargetGrid,
        scale: f32,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let profile = snapshot.device_profile;
        let sender = available_owner(profile, Business::Send);
        if snapshot.cross_device_flow_enabled && sender.is_none() {
            return ui_empty_device_card(
                tr!(mishare::sender_not_ready),
                tr!(mishare::send_identity_hint),
                palette,
            ).debug_selector(|| "mishare-sender-unavailable".into());
        }
        let visible = targets.visible();
        if visible.is_empty() {
            if !snapshot.cross_device_flow_enabled {
                return ui_empty_device_card(
                    tr!(mishare::cross_device_flow_is_off),
                    tr!(mishare::turn_on_to_discover_nearby_devices),
                    palette,
                )
                .child(
                    ui_button(
                        "mishare-enable-flow",
                        tr!(mishare::settings),
                        ButtonVariant::Subtle,
                        ButtonSize::Sm,
                        palette,
                    )
                    .debug_selector(|| "mishare-open-settings".into())
                    .on_click(cx.listener(|_, _, window, cx| {
                        cx.emit(PageEvent::OpenControl(
                            ControlTab::Interconnect,
                            window.window_handle(),
                        ));
                    })),
                );
            }
            let hint = if sender != Some(profile.mode) || profile.mode == DeviceMode::OtherPc {
                tr!(mishare::check_network_hint)
            } else if snapshot.devices.is_empty() {
                tr!(mishare::check_radios_hint)
            } else {
                tr!(mishare::unsupported_devices)
            };
            return ui_empty_device_card(
                tr!(mishare::no_available_devices),
                hint,
                palette,
            );
        }

        let has_pending = !self.pending_send_files.is_empty();
        let direct = self.send_mode != MiShareSendMode::Auto;
        let cards = visible.iter().map(|&idx| {
            let device = &snapshot.devices[idx];
            let connected = device.connected();
            let drop_id = device.id.clone();
            let card = if targets.compact {
                ui_device_drop_card(idx, device, scale, palette)
            } else {
                let pending = self.mishare_sending_target.as_deref() == Some(&device.id);
                let button = send_button(idx, pending, has_pending, direct, connected, palette);
                ui_device_card(idx, device, button, scale, palette)
            };
            let dev_name = device.display_name();
            card.id(("mishare-target", idx))
                .role(Role::Button)
                .aria_label(if direct {
                    tr!(mishare::send_direct_to, dev_name)
                } else {
                    tr!(mishare::send_to_device, dev_name)
                })
                // 离线设备不可投送：保持默认光标且不挂载点击和拖放回调。
                .when(!connected, |card| {
                    card.cursor_default()
                        .aria_description(tr!(mishare::device_disconnected))
                })
                .when(connected, |card| {
                    card.drag_over::<ExternalPaths>(move |style, _, _, _| {
                        drop_highlight(style, palette)
                    })
                    .on_drop(cx.listener(
                        move |this, paths: &ExternalPaths, _, cx| {
                            this.pending_send_files.clear();
                            this.list.top();
                            this.selected_mishare_device_id = Some(drop_id.clone());
                            let mode = this.take_send_mode();
                            this.send_files_to_target(
                                paths.paths().to_vec(),
                                Some(drop_id.clone()),
                                mode,
                                cx,
                            );
                        },
                    ))
                    .when(!targets.compact, |card| {
                        let click_id = device.id.clone();
                        card.on_click(cx.listener(move |this, _, _, cx| {
                            if !this.pending_send_files.is_empty() {
                                let files = std::mem::take(&mut this.pending_send_files);
                                this.selected_mishare_device_id = Some(click_id.clone());
                                let mode = this.take_send_mode();
                                this.send_files_to_target(
                                    files,
                                    Some(click_id.clone()),
                                    mode,
                                    cx,
                                );
                            } else {
                                this.pick_and_send_files(
                                    Some(click_id.clone()),
                                    this.send_mode,
                                    cx,
                                );
                            }
                        }))
                    })
                })
        });
        let container = div().debug_selector(|| "device-list".into()).w_full();
        let gap = px(super::strip::GAP_PX);
        if let Some(strip) = targets.strip {
            // 只在滑动期间额外构建相邻设备，超出容器的部分不接收点击。
            return container
                .relative()
                .overflow_hidden()
                .h(px(CARD_HEIGHT_PX))
                .children(cards.enumerate().map(|(i, card)| {
                    div()
                        .absolute()
                        .top_0()
                        .left(strip.pitch * i as f32 - strip.shift)
                        .w(strip.pitch - gap)
                        .child(card)
                }));
        }
        let grid = container
            .grid()
            .grid_cols(targets.columns() as u16)
            .gap(gap)
            .children(cards);
        if !targets.compact {
            return grid;
        }
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .debug_selector(|| "mishare-drag-hint".into())
                    .h(px(36.0))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(palette.text_secondary)
                    .child(
                        svg()
                            .path("icons/file_send.svg")
                            .size(px(16.0))
                            .text_color(palette.text_secondary),
                    )
                    .child(if direct {
                        tr!(mishare::drag_direct_hint)
                    } else {
                        tr!(mishare::drop_files_onto_a_device_to_send)
                    }),
            )
            .child(grid)
    }
}

fn drop_highlight(style: StyleRefinement, palette: ThemePalette) -> StyleRefinement {
    let tint = palette.drop_tint;
    style
        .bg(palette
            .elevated_bg
            .blend(tint.opacity(if palette.is_dark { 0.10 } else { 0.055 })))
        .border_1()
        .border_color(tint.opacity(0.45))
}

fn send_button(
    idx: usize,
    pending: bool,
    has_pending: bool,
    direct: bool,
    connected: bool,
    palette: ThemePalette,
) -> Div {
    let highlight = (has_pending || direct) && connected && !pending;
    let fg = if highlight {
        palette.accent
    } else if connected {
        palette.text_primary
    } else {
        palette.text_muted
    };
    let bg = if highlight {
        palette.accent_bg
    } else {
        palette.subtle_btn_bg
    };
    let accent = palette.accent;
    let accent_bg = palette.accent_bg;
    div()
        .debug_selector(|| format!("mishare-send-{idx}"))
        .flex_shrink_0()
        .whitespace_nowrap()
        .h(px(30.0))
        .px_3()
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .text_size(px(FONT_CAPTION))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .when(pending, |el| el.opacity(0.65))
        .when(!connected && !pending, |el| el.opacity(0.6))
        .when(connected, |el| {
            el.group_hover("mishare-device", move |style| {
                style.bg(accent_bg).text_color(accent)
            })
        })
        .child(
            svg()
                .path("icons/file_send.svg")
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(fg)
                .when(connected, |icon| {
                    icon.group_hover("mishare-device", move |style| style.text_color(accent))
                }),
        )
        .child(if pending {
            tr!(mishare::sending)
        } else if direct {
            tr!(mishare::send_directly)
        } else {
            tr!(mishare::send)
        })
}
