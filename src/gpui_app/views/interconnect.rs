//! `设备互联`主视图：单层顶栏、极简多设备卡片列表，保留高频直达动作并将低频控制下沉至详情页。

use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px, svg,
};

use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt,
    card_bg as comp_card_bg, ui_button, ui_empty_state_card, ui_icon_button,
};
use crate::gpui_app::components::{reset_scroll, scroll_view};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{PageEvent, WorkspacePage, impl_page_services};
use crate::gpui_app::workspace::ControlTab;
use gpui::{App, Render, Window};

mod actions;
#[path = "device_detail.rs"]
mod device_detail;

pub(crate) struct InterconnectView {
    services: ViewServices,
    confirm: ConfirmGuard,
    detail: Option<String>,
    recent_apps_loading: bool,
    device_refresh_in_flight: bool,
}
impl_page_services!(InterconnectView);
impl InterconnectView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        services.observe_runtime(cx);
        Self {
            services,
            confirm: Default::default(),
            detail: None,
            recent_apps_loading: false,
            device_refresh_in_flight: false,
        }
    }
    pub(crate) fn show_detail(&mut self, id: String, cx: &mut Context<Self>) {
        self.detail = Some(id);
        reset_scroll("device-detail-scroll");
        cx.notify();
    }
    pub(crate) fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.detail = None;
        cx.notify();
    }
    pub(crate) fn detail_title(&self, cx: &App) -> String {
        let snapshot = self.snapshot(cx);
        self.detail
            .as_ref()
            .and_then(|id| snapshot.devices.iter().find(|dev| &dev.id == id))
            .map(|dev| dev.name.clone())
            .unwrap_or_else(|| "设备信息".into())
    }
}
impl WorkspacePage for InterconnectView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        reset_scroll("find-device-scroll");
        cx.notify();
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.request_device_refresh(cx);
    }
}
impl Render for InterconnectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        let width = f32::from(window.bounds().size.width);
        let scale = window.scale_factor();
        if let Some(id) = self.detail.as_deref() {
            self.render_device_detail_subpage(id, palette, width, scale, cx)
                .into_any_element()
        } else {
            self.render_find_device_view(palette, width, scale, cx)
                .into_any_element()
        }
    }
}

impl InterconnectView {
    pub(crate) fn render_find_device_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card_bg = comp_card_bg(palette);
        let compact = window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };
        let flow_disabled = !self.snapshot(cx).cross_device_flow_enabled;
        let show_flow_banner = flow_disabled && !self.snapshot(cx).devices.is_empty();

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .h(px(HEADER_HEIGHT_PX))
                    .flex_shrink_0()
                    .pl(outer_px)
                    .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .flex()
                    .items_center()
                    .gap_2()
                    .window_drag_area()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_primary)
                            .child("设备互联"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                ui_icon_button(
                                    "find-dev-refresh-btn",
                                    "icons/refresh.svg",
                                    if self.device_refresh_in_flight {
                                        palette.accent
                                    } else {
                                        palette.text_secondary
                                    },
                                    palette,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.request_device_refresh(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "find-device-scroll",
                        div()
                            .w_full()
                            .px(outer_px)
                            .pt_1()
                            .pb_6()
                            .gap_2p5()
                            .when(show_flow_banner, |el| {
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
                                            .child(
                                                "跨设备流转已关闭，本地设备发现与互联服务已暂停",
                                            ),
                                    )
                                    .child(
                                        ui_button(
                                            "find-dev-open-flow-settings-btn",
                                            "设置",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(
                                            cx.listener(|_, _, window, cx| {
                                                cx.emit(PageEvent::OpenControl(
                                                    ControlTab::Interconnect,
                                                    window.window_handle(),
                                                ));
                                            }),
                                        ),
                                    ),
                            )
                            })
                            .when(self.snapshot(cx).devices.is_empty(), |el| {
                                if flow_disabled {
                                    el.child(
                                        ui_empty_state_card(
                                            "跨设备流转已关闭",
                                            "开启后自动发现同账号设备并保持后台连接",
                                            false,
                                            palette,
                                        )
                                        .child(
                                            div().pt_3().child(
                                                ui_button(
                                                    "find-dev-open-flow-settings-btn",
                                                    "前往开启",
                                                    ButtonVariant::AccentTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(|_, _, window, cx| {
                                                    cx.emit(PageEvent::OpenControl(
                                                        ControlTab::Interconnect,
                                                        window.window_handle(),
                                                    ));
                                                })),
                                            ),
                                        ),
                                    )
                                } else {
                                    el.child(ui_empty_state_card(
                                        "未发现设备",
                                        "请确认登录同一小米账号并开启蓝牙与 Wi-Fi",
                                        false,
                                        palette,
                                    ))
                                }
                            })
                            .children(self.snapshot(cx).devices.iter().enumerate().map(
                                |(idx, dev)| {
                                    let dev_id = dev.id.clone();
                                    let dev_id_ring = dev.id.clone();
                                    let dev_name_ring = dev.name.clone();
                                    let dev_id_mirror = dev.id.clone();
                                    let dev_name_mirror = dev.name.clone();
                                    let dev_ip_mirror = dev.ip_addresses.first().cloned();
                                    let dev_id_send = dev.id.clone();
                                    let dev_id_hotspot = dev.id.clone();
                                    let dev_name_hotspot = dev.name.clone();

                                    let is_ringing_this = self.snapshot(cx).ringfind_active
                                        && self.runtime.read(cx).ringing_device_id()
                                            == Some(dev.id.as_str());
                                    let is_mirroring_this =
                                        self.is_device_mirroring(&dev.id, &dev.ip_addresses, cx);
                                    let is_hotspot_active = self
                                        .snapshot(cx)
                                        .hotspot_for_device(&dev.id)
                                        .is_some_and(|h| h.is_active_or_opening())
                                        || self.runtime.read(cx).hotspot_target_device_id()
                                            == Some(dev.id.as_str());

                                    let status_line = match dev.screen_state_label() {
                                        Some((scr_lbl, _)) => {
                                            format!("{}  ·  {}", dev.channel_label(), scr_lbl)
                                        }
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
                                        .px(if compact { px(14.0) } else { px(16.0) })
                                        .py_2p5()
                                        .rounded(px(10.0))
                                        .bg(card_bg)
                                        .overflow_hidden()
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(palette.surface_hover))
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(PageEvent::OpenDeviceDetail(dev_id.clone()));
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
                                                .gap(if compact { px(10.0) } else { px(12.0) })
                                                .child(device_model_image_sized(
                                                    dev,
                                                    34.0,
                                                    51.0,
                                                    scale_factor,
                                                ))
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
                                                                .text_size(px(14.0))
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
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
                                                                        .w(px(6.0))
                                                                        .h(px(6.0))
                                                                        .flex_shrink_0()
                                                                        .rounded_full()
                                                                        .bg(dot_color),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .truncate()
                                                                        .text_size(px(12.0))
                                                                        .text_color(
                                                                            palette.text_secondary,
                                                                        )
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
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.toggle_device_hotspot(
                                                                    dev_id_hotspot.clone(),
                                                                    dev_name_hotspot.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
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
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.stop_propagation();
                                                        cx.emit(PageEvent::SendFiles(Some(
                                                            dev_id_send.clone(),
                                                        )));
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
                                                                .size(px(14.0))
                                                                .text_color(palette.text_muted),
                                                        ),
                                                ),
                                        )
                                },
                            )),
                    )),
            )
    }
}
