//! `设备互联`主视图：单层顶栏、极简多设备卡片列表，保留高频直达动作并将低频控制下沉至详情页。

use crate::gpui_app::components::tokens::{
    DEVICE_HEADER_HEIGHT_PX, FONT_CAPTION, FONT_PAGE_TITLE, RADIUS_CARD_SM,
};
use crate::gpui_app::components::{
    reset_scroll, scroll_view, ui_button, ui_empty_state_card, ui_icon_button, ButtonSize,
    ButtonVariant, WindowDragExt, WIN_CONTROLS_SAFE_RIGHT_PX,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use crate::gpui_app::workspace::ControlTab;
use gpui::{
    div, prelude::*, px, App, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Render, StatefulInteractiveElement, Styled, Window,
};

mod actions;
#[path = "device_detail.rs"]
mod device_detail;
mod device_row;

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
        use crate::application_api::events::Domain::*;
        services.observe_domains(&[Account, Device, Settings, Clipboard, Ring, Mirror, Hotspot], cx);
        Self {
            services,
            confirm: Default::default(),
            detail: None,
            recent_apps_loading: false,
            device_refresh_in_flight: false,
        }
    }
    pub(crate) fn show_detail(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(device) = self.snapshot(cx).devices.iter().find(|dev| dev.id == id) {
            self.query_history(
                crate::application_api::events::Domain::Clipboard,
                crate::application_api::HistoryQuery::Device { id: id.clone(), name: device.name.clone() },
                cx,
            );
        }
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
        let compact = window_width < 880.0;
        let outer_px = if compact { px(18.0) } else { px(24.0) };
        let snapshot = self.snapshot(cx);
        let empty = snapshot.devices.is_empty();

        div()
            .size_full()
            .bg(palette.bg_canvas)
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .h(px(DEVICE_HEADER_HEIGHT_PX))
                    .pt(px(10.0))
                    .flex_shrink_0()
                    .pl(outer_px + px(2.0))
                    .pr(px(WIN_CONTROLS_SAFE_RIGHT_PX))
                    .flex()
                    .items_center()
                    .gap_1()
                    .window_drag_area()
                    .child(
                        div()
                            .text_size(px(FONT_PAGE_TITLE))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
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
                                        palette.text_muted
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
                            .pt(px(1.0))
                            .pb_6()
                            .gap(px(11.0))
                            .when(!snapshot.cross_device_flow_enabled, |el| {
                                el.child(Self::flow_disabled_notice(empty, palette, cx))
                            })
                            .when(empty && snapshot.cross_device_flow_enabled, |el| {
                                el.child(ui_empty_state_card(
                                    "未发现设备",
                                    "请确认登录同一小米账号并开启蓝牙与 Wi-Fi",
                                    false,
                                    palette,
                                ))
                            })
                            .children(snapshot.devices.iter().enumerate().map(|(idx, device)| {
                                self.render_device_row(
                                    idx,
                                    device,
                                    compact,
                                    scale_factor,
                                    palette,
                                    cx,
                                )
                            })),
                    )),
            )
    }

    fn flow_disabled_notice(
        empty: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (label, variant) = if empty {
            ("前往开启", ButtonVariant::AccentTint)
        } else {
            ("设置", ButtonVariant::Subtle)
        };
        let settings = ui_button(
            "find-dev-open-flow-settings-btn",
            label,
            variant,
            ButtonSize::Sm,
            palette,
        )
        .on_click(cx.listener(|_, _, window, cx| {
            cx.emit(PageEvent::OpenControl(
                ControlTab::Interconnect,
                window.window_handle(),
            ));
        }));
        if empty {
            return ui_empty_state_card(
                "跨设备流转已关闭",
                "开启后自动发现同账号设备并保持后台连接",
                false,
                palette,
            )
            .child(div().pt_3().child(settings));
        }
        div()
            .w_full()
            .px_3p5()
            .py_2()
            .rounded(px(RADIUS_CARD_SM))
            .bg(palette.warning_bg)
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.warning)
                    .child("跨设备流转已关闭，本地设备发现与互联服务已暂停"),
            )
            .child(settings)
    }
}
