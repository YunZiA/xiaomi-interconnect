//! 以本机为中心的设备选择区。设备图、名称和操作共用一个锚点，收起操作不移动其他设备。

use gpui::{
    div, img, linear_color_stop, linear_gradient, point, prelude::*, px, relative, svg, App,
    BoxShadow, Context, CursorStyle, Div, DragMoveEvent, Empty, FontWeight, MouseButton, ObjectFit,
    Point, Render, Role, StyledImage, Window,
};

use super::InterconnectView;
use crate::application_api::{AppSnapshot, DeviceInfo};
use crate::gpui_app::assets::embedded_image_source;
use crate::gpui_app::components::{
    ui_icon_button, IconButtonExt, FONT_CAPTION, FONT_LG, FONT_TITLE, RADIUS_CONTROL,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;
use crate::i18n::{current_locale, tr, Locale};

mod artwork;
mod layout;
pub(super) use layout::HubLayout;
use layout::{DeviceDrag, ACTION_HEIGHT};

const PAGE_SIZE: usize = 4;
/// 逻辑像素，包含快捷区同时显示四项操作时的内边距。
const NODE_WIDTH: f32 = 208.0;
const HOST_DIAMETER: f32 = 158.0;

/// 设备互联首页的短提示，说明两个相邻入口的区别，不改变气泡的布局高度。
struct HubHint(String, ThemePalette);

impl Render for HubHint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(280.0))
            .px_2()
            .py_1()
            .rounded(px(RADIUS_CONTROL))
            .bg(self.1.toast_bg)
            .text_color(gpui::white())
            .text_size(px(FONT_CAPTION))
            .child(self.0.clone())
    }
}

/// 坐标为相对可用区域的图像中心。双排时需为每台设备的名称、状态及操作区预留高度。
fn peer_position(slot: usize, count: usize) -> Point<f32> {
    let y = match (count, slot) {
        (1, _) | (3, 1) => 0.37,
        (2, 0) => 0.29,
        (2, _) => 0.48,
        (_, 0 | 1) => 0.15,
        _ => 0.63,
    };
    point(if slot % 2 == 0 { 0.185 } else { 0.815 }, y)
}

impl InterconnectView {
    pub(super) fn resolve_selection(
        &mut self,
        devices: &[DeviceInfo],
        cx: &Context<Self>,
    ) -> Option<usize> {
        let generation = self.runtime.read(cx).account_generation();
        if let Some((account, id)) = &self.selected_device {
            if *account == generation {
                if let Some(idx) = devices.iter().position(|device| device.id == *id) {
                    return Some(idx);
                }
            }
        }
        let index = devices
            .iter()
            .position(DeviceInfo::connected)
            .or_else(|| devices.iter().position(DeviceInfo::supports_mirror))
            .or_else(|| devices.iter().position(DeviceInfo::supports_file_transfer))
            .or_else(|| (!devices.is_empty()).then_some(0));
        self.selected_device = index.map(|idx| (generation, devices[idx].id.clone()));
        self.actions_collapsed = false;
        index
    }

    fn select_device(&mut self, id: &str, cx: &mut Context<Self>) {
        let generation = self.runtime.read(cx).account_generation();
        self.actions_collapsed = !self.actions_collapsed
            && self
                .selected_device
                .as_ref()
                .is_some_and(|(account, selected)| *account == generation && selected == id);
        self.selected_device = Some((generation, id.to_string()));
        cx.notify();
    }

    /// 翻页同时选中新页首台设备，避免操作栏指向已经隐藏的目标。
    pub(super) fn device_pager(
        &self,
        devices: &[DeviceInfo],
        selected: usize,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let pages = devices.len().div_ceil(PAGE_SIZE);
        if pages < 2 {
            return None;
        }
        let current = selected / PAGE_SIZE;
        let arrow = |key: &'static str, icon, label: &'static str, page: usize| {
            let id = devices[page * PAGE_SIZE].id.clone();
            ui_icon_button(key, icon, palette.text_secondary, palette)
                .with_hint(label, palette)
                .on_click(cx.listener(move |this, _, _, cx| this.select_device(&id, cx)))
        };
        Some(
            div()
                .flex()
                .items_center()
                .text_size(px(FONT_CAPTION))
                .text_color(palette.text_secondary)
                .child(arrow(
                    "device-prev",
                    "icons/chevron_left.svg",
                    tr("上一组设备", "Previous devices"),
                    (current + pages - 1) % pages,
                ))
                .child(format!("{} / {pages}", current + 1))
                .child(
                    arrow(
                        "device-next",
                        "icons/chevron_right.svg",
                        tr("下一组设备", "Next devices"),
                        (current + 1) % pages,
                    )
                    .debug_selector(|| "device-next".into()),
                ),
        )
    }

    pub(super) fn device_hub(
        &mut self,
        snapshot: &AppSnapshot,
        selected: Option<usize>,
        scale: f32,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Div {
        let start = selected.map_or(0, |idx| idx / PAGE_SIZE * PAGE_SIZE);
        let devices = &snapshot.devices[start..(start + PAGE_SIZE).min(snapshot.devices.len())];
        let dense = devices.len() > 2;
        let diameter = if dense { 76.0 } else { 108.0 };
        let (places, moving) = self
            .hub_layout
            .arrange(devices, diameter, cx.has_active_drag());
        let slots = (0..devices.len())
            .filter(|slot| Some(*slot) != moving)
            .chain(moving);
        let generation = self.runtime.read(cx).account_generation();
        div()
            .debug_selector(|| "device-hub".into())
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(self.hub_layout.measure(cx.entity_id()))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<DeviceDrag>, window, cx| {
                    this.hub_layout
                        .drag_to(event.drag(cx), event.event.position);
                    cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("collapse-actions")
                    .absolute()
                    .inset_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.actions_collapsed = true;
                        cx.notify();
                    })),
            )
            .child(computer(&snapshot.device_name, palette, cx))
            .children(slots.map(|slot| {
                let device = &devices[slot];
                let idx = start + slot;
                let expanded =
                    selected == Some(idx) && !self.actions_collapsed && moving != Some(slot);
                let selected_device = selected == Some(idx);
                let id = device.id.clone();
                let detail_id = id.clone();
                let image_size = diameter * 0.64;
                let screen = device.screen_state_label().map(|(_, on)| {
                    if on {
                        tr("亮屏", "Screen on")
                    } else {
                        tr("熄屏", "Screen off")
                    }
                });
                let actions = super::actions::action_capabilities(snapshot, device);
                let has_actions = actions.screen_mirror
                    || actions.file_transfer
                    || actions.ringfind
                    || snapshot.is_device_mirroring(&device.id, &device.ip_addresses)
                    || snapshot
                        .ringfind_operations
                        .iter()
                        .any(|op| op.target.eq_ignore_ascii_case(&device.id) && op.wants_ringing())
                    || snapshot
                        .hotspot_for_device(&device.id)
                        .is_some_and(|state| state.is_active_or_opening())
                    || super::actions::can_unlock_phone(snapshot, device, actions);
                let place = places[slot];
                let view = cx.weak_entity();
                let drag = DeviceDrag {
                    generation,
                    id: id.clone(),
                };
                let dev_name = device.display_name();
                let picture = bubble(diameter, selected_device, palette)
                    .id(("hub-peer", idx))
                    .occlude()
                    .role(Role::Button)
                    .aria_expanded(expanded)
                    .aria_label(match current_locale() {
                        Locale::ZhCn => format!(
                            "{}，{}，{}{}，{}，拖动调整位置",
                            dev_name,
                            device.category_label(),
                            device.status_label(),
                            screen.map(|label| format!("，{label}")).unwrap_or_default(),
                            if has_actions {
                                "点击展开或收起快捷操作"
                            } else {
                                "点击选择设备"
                            }
                        ),
                        Locale::EnUs => format!(
                            "{}, {}, {}{}, {}, drag to reposition",
                            dev_name,
                            device.category_label(),
                            device.status_label(),
                            screen.map(|label| format!(", {label}")).unwrap_or_default(),
                            if has_actions {
                                "click to toggle quick actions"
                            } else {
                                "click to select device"
                            }
                        ),
                    })
                    .debug_selector(|| format!("device-image-{idx}"))
                    .cursor(CursorStyle::OpenHand)
                    .hover(move |s| {
                        s.border_color(palette.accent.opacity(if selected_device {
                            0.92
                        } else {
                            0.45
                        }))
                    })
                    .tooltip({
                        let hint = if expanded {
                            tr(
                                "再次点击收起快捷操作，拖动可调整位置",
                                "Click again to hide actions, drag to reposition",
                            )
                        } else if has_actions {
                            tr(
                                "点击查看快捷操作，拖动可调整位置",
                                "Click for quick actions, drag to reposition",
                            )
                        } else {
                            tr(
                                "点击选择设备，拖动可调整位置",
                                "Click to select device, drag to reposition",
                            )
                        };
                        move |_, cx| cx.new(|_| HubHint(hint.into(), palette)).into()
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &gpui::MouseDownEvent, _, _| {
                            this.hub_layout.grab(place.center, event.position);
                        }),
                    )
                    .on_drag(drag, move |drag, _, window, cx| {
                        // 原生拖动会取消随后的一次点击。移动原气泡，无需再绘制一份拖动预览。
                        let _ = view.update(cx, |this, cx| {
                            this.hub_layout.drag_to(drag, window.mouse_position());
                            cx.notify();
                        });
                        cx.new(|_| Empty)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.select_device(&id, cx)))
                    .child(artwork::device(idx, device, image_size, scale, palette));
                let name = div()
                    .id(("hub-details", idx))
                    .occlude()
                    .role(Role::Button)
                    .aria_label(match current_locale() {
                        Locale::ZhCn => format!("查看{dev_name}的详情"),
                        Locale::EnUs => format!("View details for {dev_name}"),
                    })
                    .debug_selector(|| format!("device-name-{idx}"))
                    .mt(px(if dense { 6.0 } else { 10.0 }))
                    .max_w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(3.0))
                    .text_size(px(FONT_LG))
                    .line_height(px(21.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(palette.accent))
                    .tooltip(move |_, cx| {
                        cx.new(|_| HubHint(tr("打开设备详情", "Open device details").into(), palette))
                            .into()
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PageEvent::OpenDeviceDetail(detail_id.clone()));
                    }))
                    .child(div().min_w_0().truncate().child(dev_name.to_owned()))
                    .child(
                        svg()
                            .path("icons/chevron_right.svg")
                            .size(px(14.0))
                            .flex_shrink_0()
                            .text_color(palette.text_secondary),
                    );
                positioned(place.center, NODE_WIDTH, diameter)
                    .debug_selector(|| format!("device-node-{idx}"))
                    .child(picture)
                    .child(name)
                    .child(status(idx, device, palette))
                    .when(expanded, |node| {
                        node.children(self.device_toolbar(idx, snapshot, palette, cx).map(|bar| {
                            bar.when(place.above, |bar| {
                                bar.absolute().top(px(-ACTION_HEIGHT)).mt_0()
                            })
                        }))
                    })
            }))
    }
}

fn positioned(center: Point<f32>, width: f32, diameter: f32) -> Div {
    div()
        .absolute()
        .left(relative(center.x))
        .top(relative(center.y))
        .ml(px(-width * 0.5))
        .mt(px(-diameter * 0.5))
        .w(px(width))
        .flex()
        .flex_col()
        .items_center()
}

fn bubble(diameter: f32, active: bool, palette: ThemePalette) -> Div {
    let base = palette.elevated_bg;
    let rim = gpui::white().opacity(if palette.is_dark { 0.16 } else { 0.85 });
    div()
        .size(px(diameter))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(if active {
            palette.accent.opacity(0.78)
        } else {
            rim
        })
        .bg(linear_gradient(
            145.0,
            linear_color_stop(base.opacity(0.95), 0.0),
            linear_color_stop(base.opacity(if active { 0.76 } else { 0.38 }), 0.85),
        ))
        .shadow(vec![
            BoxShadow {
                color: rim.opacity(0.80),
                blur_radius: px(14.0),
                spread_radius: px(1.0),
                offset: point(px(0.0), px(-4.0)),
                inset: true,
            },
            BoxShadow {
                color: palette.shadow_sm,
                blur_radius: px(24.0),
                spread_radius: px(-4.0),
                offset: point(px(0.0), px(9.0)),
                inset: false,
            },
            BoxShadow {
                color: palette.accent.opacity(if active { 0.18 } else { 0.0 }),
                blur_radius: px(18.0),
                spread_radius: px(1.0),
                offset: point(px(0.0), px(0.0)),
                inset: false,
            },
        ])
}

fn computer(name: &str, palette: ThemePalette, cx: &App) -> Div {
    let this_device = tr("本机", "This Device");
    positioned(point(0.5, 0.5), HOST_DIAMETER, HOST_DIAMETER)
        .child(
            bubble(HOST_DIAMETER, false, palette)
                .debug_selector(|| "hub-computer".into())
                .child(
                    img(embedded_image_source("sidebar/interconnect_computer.svg", cx))
                        .w(px(118.0))
                        .h(px(76.0))
                        .object_fit(ObjectFit::Contain),
                ),
        )
        .child(
            div()
                .mt(px(12.0))
                .w_full()
                .text_center()
                .truncate()
                .text_color(palette.text_primary)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(FONT_TITLE))
                .line_height(px(21.0))
                .child(if name.is_empty() { this_device } else { name }.to_string()),
        )
        .when(!name.is_empty() && name != this_device && name != "本机", |node| {
            node.child(
                div()
                    .text_color(palette.text_secondary)
                    .text_size(px(FONT_CAPTION))
                    .child(this_device),
            )
        })
}

/// 仅展示当前活跃通道图标与简短连接状态，避免与气泡轮廓和详情页重复堆叠信息。
fn status(idx: usize, device: &DeviceInfo, palette: ThemePalette) -> Div {
    let connected = device.connected();
    let show_wifi = connected && device.has_wlan();
    let show_ble = connected && device.has_ble();
    let label = if connected {
        tr("已连接", "Connected")
    } else {
        tr("未连接", "Disconnected")
    };
    div()
        .debug_selector(|| format!("device-status-{idx}"))
        .max_w_full()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .text_size(px(FONT_CAPTION))
        .line_height(px(18.0))
        .text_color(if connected {
            palette.connected
        } else {
            palette.text_secondary
        })
        .when(connected, |row| {
            row.child(
                div()
                    .size(px(6.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(palette.connected),
            )
        })
        .when(show_wifi || show_ble, |row| {
            row.child(
                div()
                    .debug_selector(|| format!("device-channel-{idx}"))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .flex_shrink_0()
                    .when(show_wifi, |icons| {
                        icons.child(
                            svg()
                                .debug_selector(|| format!("device-wifi-{idx}"))
                                .path("icons/wifi.svg")
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(palette.text_secondary),
                        )
                    })
                    .when(show_ble, |icons| {
                        icons.child(
                            svg()
                                .debug_selector(|| format!("device-ble-{idx}"))
                                .path("icons/bluetooth.svg")
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(palette.text_secondary),
                        )
                    }),
            )
        })
        .child(div().flex_shrink_0().child(label))
}
