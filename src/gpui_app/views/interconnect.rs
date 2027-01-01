//! 设备互联首页以本机为中心展示连接，快捷操作跟随可拖动的设备。

use crate::application_api::{AppSnapshot, DeviceMode};
use crate::gpui_app::assets::embedded_image_source;
use crate::gpui_app::components::tokens::{FONT_CAPTION, RADIUS_CARD_SM};
use crate::gpui_app::components::{
    reset_scroll, ui_button, ui_empty_state_card, ui_icon_button, ButtonSize, ButtonVariant,
    IconButtonExt,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use crate::gpui_app::views::page_layout::PageLayout;
use crate::gpui_app::workspace::{ControlTab, SidebarNavItem};
use gpui::{
    div, img, prelude::*, px, relative, App, Context, FocusHandle, IntoElement, ObjectFit,
    ParentElement, Render, StatefulInteractiveElement, Styled, StyledImage, Window,
};

mod actions;
mod cloud_peer;
#[path = "device_detail.rs"]
mod device_detail;
mod device_hub;
mod device_toolbar;
mod recent_apps;

pub(crate) struct InterconnectView {
    services: ViewServices,
    confirm: ConfirmGuard,
    detail: Option<String>,
    recent_apps_expanded: bool,
    /// 收起快捷操作时仍用账号代次和设备 ID 定位当前页，无设备时清空。
    selected_device: Option<(u64, String)>,
    hub_layout: device_hub::HubLayout,
    actions_collapsed: bool,
    recent_apps_sync: recent_apps::RecentAppsSync,
    device_refresh_in_flight: bool,
    unlocking_devices: std::collections::HashSet<String>,
    cloud_peer: cloud_peer::Selection,
    device_info_focus: FocusHandle,
    cloud_peer_focus: FocusHandle,
}
impl_page_services!(InterconnectView);
impl InterconnectView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        use crate::application_api::events::Domain::*;
        services.observe_domains(&[Clipboard, Ring, Mirror, Hotspot], cx);
        cx.subscribe(&services.runtime, |this, _, domain, cx| {
            if matches!(domain, Account | Device | Settings) {
                if *domain == Account || this.snapshot(cx).device_profile.mode != crate::application_api::DeviceMode::MacBook {
                    this.cloud_peer.reset();
                }
                this.sync_recent_apps_if_ready(cx);
                cx.notify();
            }
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            detail: None,
            recent_apps_expanded: false,
            selected_device: None,
            hub_layout: Default::default(),
            actions_collapsed: false,
            recent_apps_sync: Default::default(),
            device_refresh_in_flight: false,
            unlocking_devices: Default::default(),
            cloud_peer: Default::default(),
            device_info_focus: cx.focus_handle(),
            cloud_peer_focus: cx.focus_handle(),
        }
    }
    pub(crate) fn show_detail(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(device) = self.snapshot(cx).devices.iter().find(|dev| dev.id == id) {
            self.query_history(
                crate::application_api::events::Domain::Clipboard,
                crate::application_api::HistoryQuery::Device {
                    id: id.clone(),
                    name: device.name.clone(),
                },
                cx,
            );
        }
        self.cloud_peer.reset();
        self.detail = Some(id);
        self.recent_apps_expanded = false;
        self.sync_recent_apps_if_ready(cx);
        reset_scroll("device-detail-scroll");
        reset_scroll(device_detail::CLIPBOARD_SCROLL);
        cx.notify();
    }
    pub(crate) fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.cloud_peer.reset();
        self.detail = None;
        self.recent_apps_sync.leave();
        self.recent_apps_expanded = false;
        cx.notify();
    }
}
impl WorkspacePage for InterconnectView {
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
        if self.detail.is_some() {
            self.render_device_detail_subpage(palette, window, cx)
                .into_any_element()
        } else {
            self.render_find_device_view(palette, width, scale, cx)
                .into_any_element()
        }
    }
}

impl InterconnectView {
    fn render_find_device_view(
        &mut self,
        palette: ThemePalette,
        window_width: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let layout = PageLayout::new(window_width);
        let snapshot = self.snapshot(cx);
        let empty = snapshot.devices.is_empty();
        let selected = self.resolve_selection(&snapshot.devices, cx);
        self.hub_layout
            .sync_account(self.runtime.read(cx).account_generation());
        let connected = snapshot
            .devices
            .iter()
            .filter(|dev| dev.connected())
            .count();

        let refresh = PageLayout::trailing_icon(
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
            .with_hint(
                if self.device_refresh_in_flight {
                    tr!(devices::refreshing_status)
                } else {
                    tr!(devices::refresh_device_status)
                },
                palette,
            )
            .when(self.device_refresh_in_flight, |button| button.opacity(0.68))
            .on_click(cx.listener(|this, _, _, cx| this.request_device_refresh(cx))),
        );

        let page = layout
            .page(
                SidebarNavItem::FindDevice,
                palette,
                div()
                    .when(!empty, |tools| {
                        tools.child(
                            div()
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.text_secondary)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(div().size(px(6.0)).flex_shrink_0().rounded_full().bg(
                                    if connected > 0 {
                                        palette.connected
                                    } else {
                                        palette.text_muted
                                    },
                                ))
                                .child(if connected == 1 {
                                    tr!(devices::one_connected_device).to_owned()
                                } else {
                                    tr!(devices::connected_devices, connected)
                                }),
                        )
                    })
                    .child(
                        PageLayout::actions()
                            .ml_auto()
                            .when(!empty && self.hub_layout.is_custom(), |bar| {
                                bar.child(
                                    ui_button(
                                        "reset-device-layout",
                                        tr!(devices::reset_layout),
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .debug_selector(|| "reset-device-layout".into())
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.hub_layout.reset();
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .when_some(selected, |bar, idx| {
                                bar.children(self.device_pager(&snapshot.devices, idx, palette, cx))
                            })
                            .child(refresh),
                    ),
            )
            .when(!empty, |page| page.bg(gpui::transparent_black()))
            .child(
                PageLayout::body()
                    .px(layout.inset)
                    .pb(layout.inset)
                    .flex()
                    .flex_col()
                    .items_center()
                    .when(!snapshot.cross_device_flow_enabled, |el| {
                        el.child(Self::flow_disabled_notice(empty, palette, cx))
                    })
                    .when(!empty || snapshot.cross_device_flow_enabled, |el| {
                        el.child(self.device_hub(&snapshot, selected, scale_factor, palette, cx))
                    })
                    .when(empty && snapshot.cross_device_flow_enabled, |el| {
                        el.child(self.empty_discovery_notice(&snapshot, palette, cx))
                    }),
            );
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(palette.bg_canvas)
            .when(!empty, |root| {
                root.child(
                    // GPUI 纹理图集图块无边缘留白，背景图放大绘制时向外扩 1% 并由父容器裁剪，防止双线性采样渗入邻近图块像素。
                    img(embedded_image_source("sidebar/interconnect_sky.svg", cx))
                        .absolute()
                        .left(relative(-0.01))
                        .top(relative(-0.01))
                        .w(relative(1.02))
                        .h(relative(1.02))
                        .object_fit(ObjectFit::Fill)
                        .when(palette.is_dark, |sky| sky.opacity(0.45)),
                )
            })
            .child(page)
    }

    fn flow_disabled_notice(
        empty: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (label, variant) = if empty {
            (tr!(common::enable), ButtonVariant::AccentTint)
        } else {
            (tr!(common::settings), ButtonVariant::Subtle)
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
                tr!(common::cross_device_continuity_is_off),
                tr!(devices::auto_connect_hint),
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
                    .child(tr!(devices::continuity_disabled)),
            )
            .child(settings)
    }

    /// 结合蓝牙开关、证书状态、MacBook 扫码能力和防火墙探测展示可执行的设备发现空状态。
    fn empty_discovery_notice(
        &self,
        snapshot: &AppSnapshot,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let can_qr_add = snapshot.logged_in
            && snapshot.cross_device_flow_enabled
            && snapshot.device_profile.mode == DeviceMode::MacBook
            && snapshot.device_profile.identity_ready;
        let firewall_blocked = snapshot.firewall.needs_remediation();

        let qr_btn = |variant: ButtonVariant| {
            ui_button(
                "find-dev-empty-qr-btn",
                tr!(devices::add_device_via_qr),
                variant,
                ButtonSize::Sm,
                palette,
            )
            .debug_selector(|| "find-dev-empty-qr-btn".into())
            .on_click(cx.listener(|_, _, window, cx| {
                cx.emit(PageEvent::OpenJoinCode(window.window_handle()));
            }))
        };
        let diag_btn = |variant: ButtonVariant| {
            ui_button(
                "find-dev-empty-diag-btn",
                tr!(devices::connection_diagnostics),
                variant,
                ButtonSize::Sm,
                palette,
            )
            .debug_selector(|| "find-dev-empty-diag-btn".into())
            .on_click(cx.listener(|_, _, window, cx| {
                cx.emit(PageEvent::OpenControl(
                    ControlTab::Diagnostics,
                    window.window_handle(),
                ));
            }))
        };

        let lan_only = snapshot.device_profile.mode == DeviceMode::OtherPc;
        let (title, subtitle, actions) = if !lan_only && snapshot.ble.radio_on == Some(false) {
            let mut row = div().pt_3().flex().items_center().justify_center().gap_2();
            if can_qr_add {
                row = row
                    .child(qr_btn(ButtonVariant::Primary))
                    .child(diag_btn(ButtonVariant::Subtle));
            } else {
                row = row.child(diag_btn(ButtonVariant::AccentTint));
            }
            (
                tr!(devices::bluetooth_is_off),
                tr!(devices::enable_bluetooth_hint),
                row,
            )
        } else if !snapshot.device_profile.identity_ready {
            let cert_btn = ui_button(
                "find-dev-empty-cert-btn",
                tr!(devices::fix_certificate),
                ButtonVariant::AccentTint,
                ButtonSize::Sm,
                palette,
            )
            .debug_selector(|| "find-dev-empty-cert-btn".into())
            .on_click(cx.listener(|_, _, window, cx| {
                cx.emit(PageEvent::OpenControl(
                    ControlTab::Interconnect,
                    window.window_handle(),
                ));
            }));
            (
                tr!(devices::device_certificate_not_ready),
                tr!(devices::setup_identity_hint),
                div()
                    .pt_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(cert_btn)
                    .child(diag_btn(ButtonVariant::Subtle)),
            )
        } else if can_qr_add {
            let desc = if firewall_blocked {
                tr!(devices::firewall_hint)
            } else {
                tr!(devices::discovery_hint)
            };
            (
                tr!(devices::no_devices_found),
                desc,
                div()
                    .pt_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(qr_btn(ButtonVariant::Primary))
                    .child(diag_btn(ButtonVariant::Subtle)),
            )
        } else {
            let (t, d) = if firewall_blocked {
                (
                    tr!(devices::firewall_may_be_blocking_discovery),
                    tr!(devices::allow_inbound_hint),
                )
            } else if lan_only {
                (
                    tr!(devices::no_lan_devices_found),
                    tr!(devices::same_network_hint),
                )
            } else {
                (
                    tr!(devices::no_devices_found),
                    tr!(devices::same_account_hint),
                )
            };
            (
                t,
                d,
                div()
                    .pt_3()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(diag_btn(ButtonVariant::AccentTint)),
            )
        };

        ui_empty_state_card(title, subtitle, true, palette)
            .py_4()
            .bg(palette.bg_canvas)
            .child(actions)
    }
}
