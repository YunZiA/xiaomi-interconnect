//! 设备详情中的活动投屏与热点。投屏操作绑定具体窗口，热点操作绑定设备。

use gpui::{div, prelude::*, px, Context, Div, FontWeight, SharedString, Stateful};

use super::{AppSnapshot, DeviceDetail, HotspotDeviceView, InterconnectView};
use crate::application_api::{MirrorNavigation, MirrorSession, MirrorState};
use crate::gpui_app::components::{
    ui_button, ButtonSize, ButtonVariant, FONT_BODY_COMPACT, FONT_CAPTION,
};
use crate::i18n::{current_locale, tr, Locale};

impl DeviceDetail<'_> {
    fn session_row(&self) -> Div {
        div()
            .w_full()
            .flex_shrink_0()
            .border_t_1()
            .border_color(self.palette.border)
            .py_3()
            .flex()
            .flex_col()
    }

    pub(super) fn mirror_controls(
        &self,
        snapshot: &AppSnapshot,
        cx: &mut Context<InterconnectView>,
    ) -> Vec<Stateful<Div>> {
        let mut rows: Vec<_> = snapshot
            .mirror_sessions
            .iter()
            .filter(|session| session.device_id.eq_ignore_ascii_case(&self.device.id))
            .enumerate()
            .map(|(index, session)| self.mirror_window(index, session, cx))
            .collect();
        // 协商阶段还没有可控制的窗口，仍需允许从概览停止整机投屏。
        if rows.is_empty() && self.mirroring {
            let frames =
                snapshot.mirror_frames_for_device(&self.device.id, &self.device.ip_addresses);
            rows.push(
                self.session_row()
                    .id("dev-detail-mirror-pending")
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(self.palette.text_primary)
                    .child(if frames > 0 {
                        tr("正在投屏", "Mirroring")
                    } else {
                        tr("正在连接投屏…", "Connecting mirror…")
                    }),
            );
        }
        rows
    }

    fn mirror_window(
        &self,
        index: usize,
        session: &MirrorSession,
        cx: &mut Context<InterconnectView>,
    ) -> Stateful<Div> {
        let palette = self.palette;
        let id = session.id;
        let label = if session.screen_id == 0 {
            tr("主屏", "Main Screen").to_string()
        } else {
            match current_locale() {
                Locale::ZhCn => format!("应用窗口 {}", session.screen_id),
                Locale::EnUs => format!("App Window {}", session.screen_id),
            }
        };
        let audio = session.audio_enabled;
        let audio_label = match (session.screen_id, audio) {
            (0, true) => tr("电脑发声", "PC Audio"),
            (0, false) => tr("手机发声", "Phone Audio"),
            (_, true) => tr("本窗有声", "Audio On"),
            (_, false) => tr("本窗静音", "Muted"),
        };
        let button = |key: &'static str, label: &'static str, variant| {
            ui_button(key, label, variant, ButtonSize::Sm, palette)
        };
        let nav = [
            ("mirror-back", tr("返回", "Back"), MirrorNavigation::Back),
            ("mirror-home", tr("桌面", "Home"), MirrorNavigation::Home),
            ("mirror-recents", tr("多任务", "Recents"), MirrorNavigation::Recents),
        ];
        self.session_row()
            .id(SharedString::from(format!("mirror-window-{}", id.0)))
            .debug_selector(|| format!("mirror-window-{index}"))
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .flex_grow(1.0)
                    .whitespace_nowrap()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(palette.text_primary)
                    .child(label),
            )
            .children(nav.into_iter().map(|(key, label, nav)| {
                button(key, label, ButtonVariant::Subtle).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.send_mirror_nav_command(id, nav, label, cx);
                    },
                ))
            }))
            .child(
                button(
                    "mirror-audio",
                    audio_label,
                    if audio {
                        ButtonVariant::AccentTint
                    } else {
                        ButtonVariant::Subtle
                    },
                )
                .debug_selector(|| format!("mirror-audio-{index}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_mirror_audio_routing(id, !audio, cx);
                })),
            )
            .when(session.state == MirrorState::Streaming, |row| {
                row.child(
                    button("mirror-idr", tr("刷新画面", "Refresh Frame"), ButtonVariant::AccentTint)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.request_mirror_keyframe(id, cx)),
                        ),
                )
            })
            .child(
                button(
                    "close-mirror-session",
                    tr("关闭此窗口", "Close Window"),
                    ButtonVariant::DangerTint,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.close_mirror_session(id, cx))),
            )
    }

    pub(super) fn hotspot_status(
        &self,
        hs: &HotspotDeviceView,
        cx: &mut Context<InterconnectView>,
    ) -> Div {
        let palette = self.palette;
        let (title, color) = if hs.is_active() {
            (tr("个人热点已开启", "Personal Hotspot Active"), palette.connected)
        } else if hs.is_failed() {
            (tr("个人热点开启失败", "Failed to Start Hotspot"), palette.danger)
        } else if hs.is_closing() {
            (tr("正在关闭个人热点…", "Turning off hotspot…"), palette.warning)
        } else {
            let label = match hs.transport.as_deref() {
                Some("ble") => tr(
                    "正在通过蓝牙请求开启个人热点…",
                    "Requesting hotspot via Bluetooth…",
                ),
                Some("wlan") => tr(
                    "正在通过局域网请求开启个人热点…",
                    "Requesting hotspot via LAN…",
                ),
                _ => tr("正在请求开启个人热点…", "Requesting personal hotspot…"),
            };
            (label, palette.warning)
        };
        let connect = hs.is_active()
            && !hs.ssid.is_empty()
            && !hs.is_wifi_connecting()
            && !hs.is_wifi_connected();
        let button = |key: &'static str, label: &'static str| {
            ui_button(key, label, ButtonVariant::Subtle, ButtonSize::Sm, palette)
                .debug_selector(|| key.into())
        };
        let header = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().size(px(7.0)).rounded_full().bg(color))
            .child(
                div()
                    .flex_grow(1.0)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(palette.text_primary)
                    .child(title),
            )
            .when(hs.is_failed(), |row| {
                let id = self.device.id.clone();
                let name = self.device.name.clone();
                row.child(
                    button("hotspot-retry-btn", tr("重试", "Retry")).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.toggle_device_hotspot(id.clone(), name.clone(), cx)
                        },
                    )),
                )
            })
            .when(connect, |row| {
                let id = self.device.id.clone();
                let name = self.device.name.clone();
                let label = if hs.is_wifi_failed() {
                    tr("重试连接", "Retry")
                } else {
                    tr("连接 Wi-Fi", "Connect Wi-Fi")
                };
                row.child(
                    button("hotspot-connect-wifi-btn", label).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.connect_device_hotspot_wifi(id.clone(), name.clone(), cx)
                        },
                    )),
                )
            })
            .when(!hs.password.is_empty(), |row| {
                let password = hs.password.clone();
                row.child(
                    button("hotspot-copy-pwd-btn", tr("复制密码", "Copy Password")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.copy_text_with_toast(
                                password.clone(),
                                tr("已复制手机热点密码", "Hotspot password copied"),
                                cx,
                            )
                        }),
                    ),
                )
            });
        let mut details = Vec::new();
        if hs.is_failed() {
            details.push(hs.display_error());
        } else {
            if !hs.ssid.is_empty() {
                details.push(match current_locale() {
                    Locale::ZhCn => format!("热点名称 {}", hs.ssid),
                    Locale::EnUs => format!("SSID {}", hs.ssid),
                });
            }
            if !hs.password.is_empty() {
                details.push(match current_locale() {
                    Locale::ZhCn => format!("密码 {}", hs.password),
                    Locale::EnUs => format!("Password {}", hs.password),
                });
            }
            if let Some(band) = hs.band_label() {
                details.push(band.to_string());
            }
            if let Some(level) = hs.battery {
                details.push(match current_locale() {
                    Locale::ZhCn => format!("电量 {level}%"),
                    Locale::EnUs => format!("Battery {level}%"),
                });
            }
            if let Some(count) = hs.linked_device_numbers {
                details.push(match current_locale() {
                    Locale::ZhCn => format!("已连 {count} 台"),
                    Locale::EnUs => format!("{count} connected"),
                });
            }
        }
        self.session_row()
            .debug_selector(|| "dev-detail-hotspot-card".into())
            .gap_2()
            .text_size(px(FONT_CAPTION))
            .text_color(if hs.is_failed() {
                palette.danger
            } else {
                palette.text_secondary
            })
            .child(header)
            .when(!details.is_empty(), |card| {
                card.child(div().child(details.join("  ·  ")))
            })
            .when(hs.is_active(), |card| {
                if hs.is_wifi_connecting() {
                    card.child(tr("正在连接热点 Wi-Fi…", "Connecting to hotspot Wi-Fi…"))
                } else if hs.is_wifi_connected() {
                    card.child(
                        div()
                            .text_color(palette.connected)
                            .child(tr("已连接热点 Wi-Fi", "Connected to hotspot Wi-Fi")),
                    )
                } else if hs.is_wifi_failed() {
                    let reason = hs.wifi_error.as_deref().unwrap_or_else(|| {
                        tr(
                            "请重试连接或手动加入该热点",
                            "Please retry or join the hotspot manually",
                        )
                    });
                    card.child(div().text_color(palette.danger).child(match current_locale() {
                        Locale::ZhCn => format!("连接 Wi-Fi 失败：{reason}"),
                        Locale::EnUs => format!("Wi-Fi connection failed: {reason}"),
                    }))
                } else {
                    card
                }
            })
    }
}
