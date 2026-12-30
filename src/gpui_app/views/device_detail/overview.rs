//! 设备名称旁的信息按钮打开设备信息弹窗，连接状态只展示当前读数。

use gpui::{div, prelude::*, px, relative, svg, Context, Div, FontWeight, Role};

use super::{DetailHint, DeviceDetail, InterconnectView};
use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::components::{
    ui_icon_button, IconButtonExt, FONT_BODY_SM, FONT_CAPTION, FONT_PAGE_TITLE,
};
use crate::gpui_app::views::page::PageEvent;
use crate::i18n::{current_locale, tr, Locale};

impl DeviceDetail<'_> {
    pub(super) fn overview(
        &self,
        scale: f32,
        extra_gap: f32,
        apps: Option<Div>,
        cx: &mut Context<InterconnectView>,
    ) -> Div {
        let device = self.device;
        let palette = self.palette;
        let info_action = tr("查看设备信息", "View device info");
        let info = ui_icon_button(
            "dev-detail-toggle-info",
            "icons/info.svg",
            palette.accent,
            palette,
        )
        .with_hint(info_action, palette)
        .debug_selector(|| "dev-detail-toggle-info".into())
        .rounded_full()
        .on_click(cx.listener(|_, _, _, cx| cx.emit(PageEvent::OpenDeviceInfo)));
        let name = div()
            .debug_selector(|| "dev-detail-name".into())
            .min_w_0()
            .truncate()
            .text_size(px(FONT_PAGE_TITLE))
            .line_height(px(30.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text_primary)
            .child(device.display_name().to_owned());

        let actions = self.quick_actions(cx);
        let align_top = actions.is_some() && apps.is_some();
        let edge = if apps.is_some() { 176.0 } else { 112.0 };
        let picture = div()
            .debug_selector(|| "dev-detail-picture".into())
            .size(px(edge))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .when(!device.connected(), |frame| frame.opacity(0.5))
            .child(device_model_image_sized(device, edge, edge, scale));
        let controls = div()
            .min_w_0()
            .w(px(416.0))
            .flex()
            .flex_col()
            .items_start()
            .when(align_top, |body| body.pt_1())
            .child(
                div()
                    .w_full()
                    .pl(px(18.0))
                    .pr(px(18.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .child(name)
                            .child(info),
                    )
                    .child(self.status()),
            )
            .when_some(actions, |body, actions| body.child(actions.mt_6()))
            .when_some(apps, |body, apps| body.child(apps.mt_5()));
        div()
            .debug_selector(|| "dev-detail-overview".into())
            .w_full()
            .pt(px(35.0 + extra_gap))
            .pb(px(43.0 + extra_gap))
            .flex()
            .items_center()
            .when(align_top, |row| row.items_start())
            .justify_center()
            .gap_2()
            .child(picture)
            .child(controls)
    }

    fn status(&self) -> impl IntoElement {
        let device = self.device;
        let palette = self.palette;
        let connected = device.connected();
        let wifi = connected && device.has_wlan();
        let bluetooth = connected && device.has_ble();
        let battery = device.battery.filter(|v| (connected || device.battery_from_cloud) && *v <= 100);
        let label = if connected {
            tr("已连接", "Connected")
        } else {
            tr("未连接", "Disconnected")
        };
        let mut summary = if wifi || bluetooth {
            format!("{} · {}", tr("已连接", "Connected"), device.channel_label())
        } else {
            label.into()
        };
        if let Some(level) = battery {
            summary.push_str(&match current_locale() {
                Locale::ZhCn => format!(" · 电量 {level}%"),
                Locale::EnUs => format!(" · Battery {level}%"),
            });
            if let Some(charging) = device.battery_charging {
                summary.push_str(if charging {
                    tr(" · 充电中", " · Charging")
                } else {
                    tr(" · 未充电", " · Not charging")
                });
            }
            summary.push_str(if device.battery_from_cloud {
                tr(" · 云端上报", " · Cloud")
            } else {
                tr(" · 本地同步", " · Local")
            });
            if let Some(time) = device.battery_updated_ms {
                summary.push_str(&format!(
                    " · {}",
                    crate::gpui_app::views::micloud::format_timestamp_ms(time as i64)
                ));
            }
        }
        div()
            .id("dev-detail-status")
            .debug_selector(|| "dev-detail-status".into())
            .aria_label(summary.clone())
            .tooltip(move |_, cx| cx.new(|_| DetailHint(summary.clone(), palette)).into())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_1p5()
            .text_color(palette.text_secondary)
            .text_size(px(FONT_CAPTION))
            .line_height(px(18.0))
            .when(wifi, |row| {
                row.child(
                    svg()
                        .debug_selector(|| "dev-detail-wifi".into())
                        .path("icons/wifi.svg")
                        .size(px(13.0))
                        .text_color(palette.text_secondary),
                )
            })
            .when(bluetooth, |row| {
                row.child(
                    svg()
                        .debug_selector(|| "dev-detail-bluetooth".into())
                        .path("icons/bluetooth.svg")
                        .size(px(13.0))
                        .text_color(palette.text_secondary),
                )
            })
            .when(!wifi && !bluetooth, |row| row.child(label))
            .when_some(battery, |row, level| row.child(self.battery(level).ml_1()))
            .when(battery.is_some() && device.battery_charging == Some(true), |row| {
                row.child(tr("充电中", "Charging"))
            })
            .when(battery.is_some() && device.battery_from_cloud, |row| {
                row.child(tr("云端", "Cloud"))
            })
    }

    fn battery(&self, level: u8) -> Div {
        let palette = self.palette;
        let color = if level <= 20 {
            palette.danger
        } else {
            palette.connected
        };
        div()
            .debug_selector(|| "dev-detail-battery".into())
            .flex()
            .items_center()
            .child(
                div()
                    .w(px(19.0))
                    .h(px(10.0))
                    .border_1()
                    .border_color(palette.text_secondary)
                    .rounded(px(3.0))
                    .p(px(1.0))
                    .child(
                        div()
                            .h_full()
                            .w(relative(f32::from(level) / 100.0))
                            .rounded(px(1.0))
                            .bg(color),
                    ),
            )
            .child(
                div()
                    .ml(px(1.0))
                    .w(px(1.5))
                    .h(px(4.0))
                    .rounded_full()
                    .bg(palette.text_secondary),
            )
            .child(div().ml_1().child(format!("{level}%")))
    }

    fn quick_actions(&self, cx: &mut Context<InterconnectView>) -> Option<Div> {
        let device = self.device;
        let palette = self.palette;
        let hotspot = self.hotspot.is_some_and(|hs| hs.is_active_or_opening());
        let show_mirror = self.actions.screen_mirror || self.mirroring;
        let send = self.actions.file_transfer;
        let browse = self.actions.remote_files;
        let show_hotspot = self.actions.hotspot || hotspot;
        let show_ring = self.actions.ringfind || self.ringing;
        let show_unlock = self.can_unlock;
        if !(show_mirror || send || browse || show_hotspot || show_ring || show_unlock) {
            return None;
        }
        let normal = (palette.text_primary, palette.subtle_btn_bg);
        let stop = (palette.danger, palette.danger_bg);
        let dev_name = device.display_name();
        let button = |key: &'static str,
                      label: &'static str,
                      icon: &'static str,
                      (color, bg): (gpui::Hsla, gpui::Hsla)| {
            div()
                .id(key)
                .group("device-quick-action")
                .debug_selector(|| key.into())
                .role(Role::Button)
                .aria_label(match current_locale() {
                    Locale::ZhCn => format!("{label}，{dev_name}"),
                    Locale::EnUs => format!("{label}, {dev_name}"),
                })
                .w(px(80.0))
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .whitespace_nowrap()
                .cursor_pointer()
                .text_size(px(FONT_BODY_SM))
                .line_height(px(18.0))
                .text_color(palette.text_primary)
                .child(
                    div()
                        .size(px(34.0))
                        .rounded_full()
                        .bg(bg)
                        .group_hover("device-quick-action", move |style| {
                            style.bg(color.opacity(0.12))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(svg().path(icon).size(px(17.0)).text_color(color)),
                )
                .child(label)
        };
        Some(
            div()
                .w_full()
                .flex()
                .gap_1()
                .items_center()
                .when(show_mirror, |row| {
                    let id = device.id.clone();
                    let name = device.name.clone();
                    let ip = device.ip_addresses.first().cloned();
                    row.child(
                        button(
                            "dev-detail-mirror-btn",
                            if self.mirroring {
                                tr("停止投屏", "Stop")
                            } else {
                                tr("投屏", "Mirror")
                            },
                            "icons/screen_cast.svg",
                            if self.mirroring {
                                stop
                            } else {
                                (palette.accent, palette.accent_bg)
                            },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_device_mirror(id.clone(), name.clone(), ip.clone(), cx);
                        })),
                    )
                })
                .when(send, |row| {
                    let id = device.id.clone();
                    row.child(
                        button(
                            "dev-detail-send-file-btn",
                            tr("传文件", "Send Files"),
                            "icons/file_send.svg",
                            normal,
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PageEvent::SendFiles(Some(id.clone())))
                        })),
                    )
                })
                .when(browse, |row| {
                    let id = device.id.clone();
                    row.child(
                        button(
                            "dev-detail-remote-files-btn",
                            tr("文件管理", "Files"),
                            "icons/nav_files.svg",
                            normal,
                        )
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(PageEvent::OpenRemoteFiles(id.clone()))
                        })),
                    )
                })
                .when(show_hotspot, |row| {
                    let id = device.id.clone();
                    let name = device.name.clone();
                    let label = if hotspot {
                        tr("关闭热点", "Stop Hotspot")
                    } else {
                        tr("开启热点", "Hotspot")
                    };
                    row.child(
                        button(
                            "dev-detail-hotspot-btn",
                            label,
                            "icons/hotspot.svg",
                            if hotspot { stop } else { normal },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_device_hotspot(id.clone(), name.clone(), cx);
                        })),
                    )
                })
                .when(show_ring, |row| {
                    let id = device.id.clone();
                    let name = device.name.clone();
                    let label = if self.ringing {
                        tr("停止响铃", "Stop Ring")
                    } else {
                        tr("响铃查找", "Ring")
                    };
                    row.child(
                        button(
                            "dev-detail-ring-btn",
                            label,
                            "icons/ring.svg",
                            if self.ringing { stop } else { normal },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_device_ring(id.clone(), name.clone(), cx);
                        })),
                    )
                })
                .when(show_unlock, |row| {
                    let id = device.id.clone();
                    let name = device.name.clone();
                    row.child(
                        button(
                            "dev-detail-unlock-btn",
                            tr("解锁手机", "Unlock Phone"),
                            "icons/eye_open.svg",
                            (palette.accent, palette.accent_bg),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.unlock_phone(id.clone(), name.clone(), cx);
                        })),
                    )
                })
        )
    }
}
