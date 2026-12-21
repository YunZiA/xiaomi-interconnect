use gpui::{Context, IntoElement, ParentElement, Styled, div, prelude::*, px};

use crate::gpui_app::backend::ClipboardItemView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, ui_button, ui_kv_row,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, device_model_image_sized, scroll_view};

impl InterconnectWorkspace {
    pub(crate) fn render_device_detail_subpage(
        &self,
        device_id: &str,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(device) = self
            .snapshot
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
        let is_ringing_this = self.snapshot.ringfind_active
            && self.ringing_device_id.as_deref() == Some(device.id.as_str());
        let is_mirroring_this = self.is_device_mirroring(&device.id, &device.ip_addresses);
        let hotspot_state = self.snapshot.hotspot_for_device(&device.id).cloned();
        let is_hotspot_active = hotspot_state
            .as_ref()
            .is_some_and(|h| h.is_active_or_opening())
            || self.hotspot_target_device_id.as_deref() == Some(device.id.as_str());
        let recent_apps = self.snapshot.recent_apps_for_device(&device.id);
        let recent_apps_loading = self.recent_apps_loading;
        let mirror_frames = self
            .snapshot
            .mirror_frames_for_device(&device.id, &device.ip_addresses);
        let mirror_audio_on_pc = self
            .snapshot
            .mirror_audio_for_device(&device.id, &device.ip_addresses);
        let scale_factor = self.window_scale_factor;
        let device_history: Vec<ClipboardItemView> = self
            .snapshot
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

        let ip_display = if device.ip_addresses.is_empty() {
            "蓝牙连接".to_string()
        } else {
            device.ip_addresses.join(", ")
        };

        let compact = self.window_width < 880.0;
        let model_lbl = device
            .model_display_label()
            .unwrap_or_else(|| device.category_label().to_string());
        let hero_meta = match device.screen_state_label() {
            Some((scr_lbl, _)) => format!("{model_lbl}  ·  {}  ·  {scr_lbl}", device.channel_label()),
            None => format!("{model_lbl}  ·  {}", device.channel_label()),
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
                        .rounded(px(12.0))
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
                                                        .text_size(px(12.0))
                                                        .text_color(palette.text_secondary)
                                                        .child(hero_meta),
                                                ),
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected_mishare_device_id =
                                            Some(dev_id_send.clone());
                                        this.pick_and_send_files(Some(dev_id_send.clone()), cx);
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_remote_files_for_device(
                                            dev_id_files.clone(),
                                            cx,
                                        );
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
                            .px_5()
                            .py_3p5()
                            .rounded(px(10.0))
                            .bg(palette.surface)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .w(px(8.0))
                                            .h(px(8.0))
                                            .rounded_full()
                                            .bg(palette.connected),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(gpui::FontWeight::BOLD)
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
                                    .gap_2()
                                    .child({
                                        let dev_id_nav = device.id.clone();
                                        ui_button(
                                            "mirror-nav-back-btn",
                                            "返回",
                                            ButtonVariant::Subtle,
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::services::mirror::protocol::command_type::BACK,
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
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::services::mirror::protocol::command_type::HOME,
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
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.send_mirror_nav_command(
                                                dev_id_nav.clone(),
                                                crate::services::mirror::protocol::command_type::MENU,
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
                                            ButtonSize::Md,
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
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_mirror_keyframe(dev_id_idr.clone(), cx);
                                        }))
                                    }),
                            ),
                    )
                })
                // 手机个人热点状态卡片（开启中 / 已就绪 / 含 SSID 与密码信息时展示）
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
                        let pwd_copy = hs.password.clone();
                        el.child(
                            div()
                                .w_full()
                                .p_4()
                                .rounded(px(10.0))
                                .bg(palette.surface)
                                .flex()
                                .flex_col()
                                .gap_3()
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
                                                .gap_2p5()
                                                .child(
                                                    div()
                                                        .w(px(8.0))
                                                        .h(px(8.0))
                                                        .rounded_full()
                                                        .bg(dot_color),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(13.0))
                                                        .font_weight(gpui::FontWeight::BOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(status_text),
                                                ),
                                        )
                                        .when(!hs.password.is_empty(), |hdr| {
                                            hdr.child(
                                                ui_button(
                                                    "hotspot-copy-pwd-btn",
                                                    "复制热点密码",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Md,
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
                                .when(!hs.ssid.is_empty(), |card| {
                                    card.child(self.render_kv_row(
                                        "热点名称 (SSID)",
                                        &hs.ssid,
                                        palette,
                                        hs.password.is_empty()
                                            && hs.band_label().is_none()
                                            && hs.battery.is_none()
                                            && hs.linked_device_numbers.is_none(),
                                    ))
                                })
                                .when(!hs.password.is_empty(), |card| {
                                    card.child(self.render_kv_row(
                                        "热点密码",
                                        &hs.password,
                                        palette,
                                        hs.band_label().is_none()
                                            && hs.battery.is_none()
                                            && hs.linked_device_numbers.is_none(),
                                    ))
                                })
                                .when_some(hs.band_label(), |card, band| {
                                    card.child(self.render_kv_row(
                                        "热点频段",
                                        band,
                                        palette,
                                        hs.battery.is_none() && hs.linked_device_numbers.is_none(),
                                    ))
                                })
                                .when_some(hs.battery, |card, bat| {
                                    card.child(self.render_kv_row(
                                        "手机电量",
                                        &format!("{bat}%"),
                                        palette,
                                        hs.linked_device_numbers.is_none(),
                                    ))
                                })
                                .when_some(hs.linked_device_numbers, |card, count| {
                                    card.child(self.render_kv_row(
                                        "已连接设备",
                                        &format!("{count} 台"),
                                        palette,
                                        true,
                                    ))
                                }),
                        )
                    },
                )
                // 手机最近应用与独立窗口投屏卡片
                .child(
                    div()
                        .w_full()
                        .p_4()
                        .rounded(px(10.0))
                        .bg(palette.surface)
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.0))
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
                                    .text_size(px(12.0))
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
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.0))
                                            .bg(palette.surface_subtle)
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .font_weight(gpui::FontWeight::MEDIUM)
                                                    .text_color(palette.text_primary)
                                                    .child(label),
                                            )
                                            .child(
                                                ui_button(
                                                    ("dev-detail-open-recent-app-btn", idx),
                                                    "打开",
                                                    ButtonVariant::AccentTint,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.launch_recent_app(
                                                        dev_id_open.clone(),
                                                        pkg.clone(),
                                                        label_toast.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                    })),
                            )
                        }),
                )
                // 连接参数详情卡片
                .child(
                    div()
                        .w_full()
                        .px_4()
                        .py_3()
                        .rounded(px(12.0))
                        .bg(palette.surface)
                        .flex()
                        .flex_col()
                        .when(!device.ssid.is_empty(), |el| {
                            el.child(self.render_kv_row("Wi-Fi", &device.ssid, palette, false))
                        })
                        .child(self.render_kv_row("网络地址", &ip_display, palette, false))
                        .child(self.render_kv_row(
                            "通道状态",
                            if connected { "已连接" } else { "连接中" },
                            palette,
                            true,
                        )),
                )
                .when(!device_history.is_empty(), |el| {
                    el.child(
                        div()
                            .w_full()
                            .pt_2()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_secondary)
                            .child("剪贴板记录"),
                    )
                })
                .children(
                    device_history
                        .into_iter()
                        .map(|item| self.render_resources_clipboard_row(item, palette, cx)),
                ),
        )
        .into_any_element()
    }

    pub(crate) fn render_kv_row(
        &self,
        label: &str,
        value: &str,
        palette: ThemePalette,
        last: bool,
    ) -> impl IntoElement {
        ui_kv_row(label, value, palette, last)
    }
}
