use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_SM, FONT_CAPTION, FONT_CAPTION_COMPACT, RADIUS_CARD, RADIUS_CARD_SM, RADIUS_MD};
use gpui::{
    Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled, div, prelude::*, px,
};

use super::InterconnectView;
use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::backend::ClipboardItemView;
use crate::gpui_app::components::render_clipboard_row;
use crate::gpui_app::components::scroll_view;
use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::PageEvent;
use crate::gpui_app::workspace::SidebarNavItem;

impl InterconnectView {
    pub(crate) fn render_device_detail_subpage(
        &self,
        device_id: &str,
        palette: ThemePalette,
        window_width: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(device) = self
            .snapshot(cx)
            .devices
            .iter()
            .find(|d| d.id == device_id)
            .cloned()
        else {
            return div()
                .p_8()
                .text_color(palette.text_secondary)
                .child("该设备当前已离线或不在发现列表中")
                .into_any_element();
        };

        let connected = device.connected();
        let dev_id_send = device.id.clone();
        let dev_id_files = device.id.clone();
        let dev_id_ring = device.id.clone();
        let dev_name_ring = device.name.clone();
        let dev_id_mirror = device.id.clone();
        let dev_name_mirror = device.name.clone();
        let dev_ip_mirror = device.ip_addresses.first().cloned();
        let dev_id_hotspot = device.id.clone();
        let dev_name_hotspot = device.name.clone();
        let dev_id_recent = device.id.clone();
        let dev_name_recent = device.name.clone();
        let is_ringing_this = self.snapshot(cx).ringfind_operations.iter()
            .any(|operation| operation.target.eq_ignore_ascii_case(&device.id) && operation.wants_ringing());
        let is_mirroring_this = self.is_device_mirroring(&device.id, &device.ip_addresses, cx);
        let hotspot_state = self.snapshot(cx).hotspot_for_device(&device.id).cloned();
        let is_hotspot_active = hotspot_state
            .as_ref()
            .is_some_and(|h| h.is_active_or_opening())
            || self.runtime.read(cx).hotspot_target_device_id() == Some(device.id.as_str());
        let recent_apps = self.snapshot(cx).recent_apps_for_device(&device.id);
        let recent_apps_loading = self.recent_apps_loading;
        let mirror_frames = self
            .snapshot(cx)
            .mirror_frames_for_device(&device.id, &device.ip_addresses);
        let mirror_audio_on_pc = self
            .snapshot(cx)
            .mirror_audio_for_device(&device.id, &device.ip_addresses);
        let device_history: Vec<ClipboardItemView> = self
            .snapshot(cx)
            .history
            .iter()
            .filter(|item| {
                if !item.is_across_devices {
                    return false;
                }
                if !device.id.is_empty()
                    && item
                        .source_device_id
                        .as_deref()
                        .is_some_and(|sid| sid.eq_ignore_ascii_case(&device.id))
                {
                    return true;
                }
                item.source_device_name.as_deref() == Some(device.name.as_str())
            })
            .cloned()
            .collect();

        let total_device_history = device_history.len();
        let device_history_top: Vec<ClipboardItemView> =
            device_history.into_iter().take(5).collect();

        let ip_display = if device.ip_addresses.is_empty() {
            "蓝牙连接".to_string()
        } else {
            device.ip_addresses.join(", ")
        };

        let compact = window_width < 880.0;
        let model_lbl = device
            .model_display_label()
            .unwrap_or_else(|| device.category_label().to_string());
        let hero_meta = match device.screen_state_label() {
            Some((scr_lbl, _)) => {
                format!("{model_lbl}  ·  {}  ·  {scr_lbl}", device.channel_label())
            }
            None => format!("{model_lbl}  ·  {}", device.channel_label()),
        };
        let network_line = if device.ssid.is_empty() {
            ip_display
        } else {
            format!("{}  ·  {}", device.ssid, ip_display)
        };

        scroll_view(
            "device-detail-scroll",
            div()
                .w_full()
                .px(if compact { px(20.0) } else { px(28.0) })
                .pt_2()
                .pb_6()
                .gap_3()
                // 顶部主概览卡片（设备造型图、内联状态副标题与全套操作入口）
                .child(
                    div()
                        .w_full()
                        .px_4()
                        .py_3p5()
                        .rounded(px(RADIUS_CARD))
                        .bg(palette.surface)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_4()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .items_center()
                                .gap_3p5()
                                .child(device_model_image_sized(
                                    &device,
                                    40.0,
                                    60.0,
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
                                                .text_size(px(15.5))
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(palette.text_primary)
                                                .child(device.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .w(px(6.5))
                                                        .h(px(6.5))
                                                        .flex_shrink_0()
                                                        .rounded_full()
                                                        .bg(if connected {
                                                            palette.connected
                                                        } else {
                                                            palette.text_muted
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_size(px(FONT_CAPTION))
                                                        .text_color(palette.text_secondary)
                                                        .child(hero_meta),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(px(FONT_CAPTION_COMPACT))
                                                .text_color(palette.text_muted)
                                                .child(network_line),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_end()
                                .gap_1p5()
                                .child(
                                    ui_button(
                                        "dev-detail-mirror-btn",
                                        if is_mirroring_this {
                                            "停止"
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
                                        this.toggle_device_mirror(
                                            dev_id_mirror.clone(),
                                            dev_name_mirror.clone(),
                                            dev_ip_mirror.clone(),
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-hotspot-btn",
                                        if is_hotspot_active {
                                            "关闭热点"
                                        } else {
                                            "热点"
                                        },
                                        if is_hotspot_active {
                                            ButtonVariant::DangerTint
                                        } else {
                                            ButtonVariant::Subtle
                                        },
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_device_hotspot(
                                            dev_id_hotspot.clone(),
                                            dev_name_hotspot.clone(),
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-send-file-btn",
                                        "传文件",
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(PageEvent::SendFiles(Some(dev_id_send.clone())));
})),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-remote-files-btn",
                                        "文件",
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(PageEvent::OpenRemoteFiles(dev_id_files.clone()));
})),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-ring-btn",
                                        if is_ringing_this {
                                            "停止"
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
                                        this.toggle_device_ring(
                                            dev_id_ring.clone(),
                                            dev_name_ring.clone(),
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
                // 投屏处于活跃状态时展示实时投屏控制栏
                .when(is_mirroring_this, |el| {
                    el.child(
                        div()
                            .w_full()
                            .px_4()
                            .py_2p5()
                            .rounded(px(RADIUS_CARD_SM))
                            .bg(palette.surface)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded_full()
                                            .bg(palette.connected),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(FONT_BODY_COMPACT))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(palette.text_primary)
                                            .child(if mirror_frames > 0 {
                                                "正在投屏".to_string()
                                            } else {
                                                "正在连接投屏…".to_string()
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child({
                                        let dev_id_nav = device.id.clone();
                                        ui_button(
                                            "mirror-nav-back-btn",
                                            "返回",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::gpui_app::backend::MirrorNavigation::Back,
                                                "返回",
                                                cx,
                                            );
                                        }))
                                    })
                                    .child({
                                        let dev_id_nav = device.id.clone();
                                        ui_button(
                                            "mirror-nav-home-btn",
                                            "桌面",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::gpui_app::backend::MirrorNavigation::Home,
                                                "桌面",
                                                cx,
                                            );
                                        }))
                                    })
                                    .child({
                                        let dev_id_nav = device.id.clone();
                                        ui_button(
                                            "mirror-nav-menu-btn",
                                            "多任务",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::gpui_app::backend::MirrorNavigation::Recents,
                                                "多任务",
                                                cx,
                                            );
                                        }))
                                    })
                                    .child({
                                        let dev_id_aud = device.id.clone();
                                        let dev_ip_aud = device.ip_addresses.first().cloned();
                                        ui_button(
                                            "mirror-audio-route-btn",
                                            if mirror_audio_on_pc {
                                                "电脑发声"
                                            } else {
                                                "手机发声"
                                            },
                                            if mirror_audio_on_pc {
                                                ButtonVariant::AccentTint
                                            } else {
                                                ButtonVariant::Subtle
                                            },
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_mirror_audio_routing(
                                                dev_id_aud.clone(),
                                                dev_ip_aud.clone(),
                                                cx,
                                            );
                                        }))
                                    })
                                    .child({
                                        let dev_id_idr = device.id.clone();
                                        ui_button(
                                            "mirror-idr-btn",
                                            "刷新画面",
                                            ButtonVariant::AccentTint,
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_mirror_keyframe(dev_id_idr.clone(), cx);
                                        }))
                                    }),
                            ),
                    )
                })
                // 手机个人热点状态卡片（紧凑两行展示）
                .when(
                    is_hotspot_active
                        || hotspot_state
                            .as_ref()
                            .is_some_and(|h| !h.ssid.is_empty() || h.is_failed()),
                    |el| {
                        let hs = hotspot_state.clone().unwrap_or_default();
                        let status_text = if hs.is_active() {
                            "手机个人热点已开启"
                        } else if hs.is_failed() {
                            "手机个人热点开启失败"
                        } else {
                            "正在请求手机开启个人热点…"
                        };
                        let dot_color = if hs.is_active() {
                            palette.connected
                        } else if hs.is_failed() {
                            palette.danger
                        } else {
                            palette.warning
                        };
                        let mut parts = Vec::new();
                        if !hs.ssid.is_empty() {
                            parts.push(format!("SSID: {}", hs.ssid));
                        }
                        if !hs.password.is_empty() {
                            parts.push(format!("密码: {}", hs.password));
                        }
                        if let Some(band) = hs.band_label() {
                            parts.push(band.to_string());
                        }
                        if let Some(bat) = hs.battery {
                            parts.push(format!("电量 {bat}%"));
                        }
                        if let Some(count) = hs.linked_device_numbers {
                            parts.push(format!("已连 {count} 台"));
                        }
                        let detail_line = parts.join("  ·  ");
                        let pwd_copy = hs.password.clone();
                        el.child(
                            div()
                                .w_full()
                                .px_4()
                                .py_3()
                                .rounded(px(RADIUS_CARD_SM))
                                .bg(palette.surface)
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .w(px(7.0))
                                                        .h(px(7.0))
                                                        .rounded_full()
                                                        .bg(dot_color),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(FONT_BODY_COMPACT))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(status_text),
                                                ),
                                        )
                                        .when(!hs.password.is_empty(), |hdr| {
                                            hdr.child(
                                                ui_button(
                                                    "hotspot-copy-pwd-btn",
                                                    "复制密码",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_text_with_toast(
                                                        pwd_copy.clone(),
                                                        "已复制手机热点密码",
                                                        cx,
                                                    );
                                                })),
                                            )
                                        }),
                                )
                                .when(!detail_line.is_empty(), |card| {
                                    card.child(
                                        div()
                                            .w_full()
                                            .truncate()
                                            .text_size(px(FONT_CAPTION))
                                            .text_color(palette.text_secondary)
                                            .child(detail_line),
                                    )
                                }),
                        )
                    },
                )
                // 手机最近应用（单行可点击胶囊直达启动）
                .child(
                    div()
                        .w_full()
                        .p_4()
                        .rounded(px(RADIUS_CARD_SM))
                        .bg(palette.surface)
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(FONT_BODY_COMPACT))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(palette.text_secondary)
                                        .child("最近应用"),
                                )
                                .child(
                                    ui_button(
                                        "dev-detail-query-recent-apps-btn",
                                        if recent_apps_loading {
                                            "同步中…"
                                        } else {
                                            "刷新"
                                        },
                                        ButtonVariant::Subtle,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.refresh_recent_apps(
                                            dev_id_recent.clone(),
                                            dev_name_recent.clone(),
                                            cx,
                                        );
                                    })),
                                ),
                        )
                        .when(recent_apps.is_empty(), |card| {
                            card.child(
                                div()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.text_muted)
                                    .child("点击「刷新」获取手机最近任务"),
                            )
                        })
                        .when(!recent_apps.is_empty(), |card| {
                            let dev_id_open_base = device.id.clone();
                            card.child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(recent_apps.iter().enumerate().map(|(idx, app)| {
                                        let pkg = app.package_name.clone();
                                        let label = app.display_name().to_owned();
                                        let label_toast = label.clone();
                                        let dev_id_open = dev_id_open_base.clone();
                                        div()
                                            .id(("dev-detail-open-recent-app-btn", idx))
                                            .px_3()
                                            .py_1p5()
                                            .rounded(px(RADIUS_MD))
                                            .bg(palette.surface_subtle)
                                            .cursor_pointer()
                                            .hover(move |s| {
                                                s.bg(palette.accent_bg).text_color(palette.accent)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.launch_recent_app(
                                                    dev_id_open.clone(),
                                                    pkg.clone(),
                                                    label_toast.clone(),
                                                    cx,
                                                );
                                            }))
                                            .text_size(px(FONT_BODY_SM))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                            .text_color(palette.text_primary)
                                            .child(label)
                                    })),
                            )
                        }),
                )
                .when(!device_history_top.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .pt_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(FONT_BODY_COMPACT))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_secondary)
                                    .child("最近剪贴板"),
                            )
                            .when(total_device_history > 5, |row| {
                                row.child(
                                    ui_button(
                                        "dev-detail-all-clip-btn",
                                        "全部",
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        palette,
                                    )
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(PageEvent::Navigate(SidebarNavItem::Clipboard));
})),
                                )
                            }),
                    )
                })
                .children(
                    device_history_top
                        .into_iter()
                        .map(|item| render_clipboard_row(item, palette, cx, |_, item, cx| cx.emit(PageEvent::CopyClipboard(item)), |_, id, cx| cx.emit(PageEvent::ToggleClipboardFavorite(id)), |_, item, cx| cx.emit(PageEvent::OpenItemDetail(item)))),
                ),
        )
        .into_any_element()
    }
}
