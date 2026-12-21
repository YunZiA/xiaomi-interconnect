use gpui::{
    Context, ExternalPaths, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px, rgb,
};

use crate::gpui_app::backend::MiShareTransferView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, PillTone, card_bg as comp_card_bg, ui_button, ui_button_label,
    ui_channel_badge, ui_empty_state_card, ui_file_icon_box, ui_progress_bar,
    ui_screen_state_badge, ui_section_title, ui_status_pill,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, device_model_image_element, scroll_view};

impl InterconnectWorkspace {
    /// `小米互传` (MiShare) View:
    /// Displays connected devices with inline sending status + persistent/live transfer records.
    pub(crate) fn render_mishare_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let devices = &self.snapshot.devices;
        let scale_factor = self.window_scale_factor;
        let card_bg = comp_card_bg(palette);
        let hover_border: gpui::Hsla = rgb(0x3478F6).into();
        let active_transfer = self.snapshot.transfers.iter().find(|t| !t.is_complete);
        let header_dl_dir = crate::continuity::channel_rpc::resolve_download_dir();
        scroll_view(
            "mishare-view-scroll",
            div()
                .w_full()
                .px_12()
                .pt_5()
                .pb_8()
                .gap_5()
                // 1. Target Devices Section
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(ui_section_title(
                                    format!("可投送设备 ({})", devices.len()),
                                    palette,
                                ))
                                .child(
                                    div()
                                        .whitespace_nowrap()
                                        .text_size(px(12.0))
                                        .text_color(palette.text_muted)
                                        .child("支持直接拖拽文件至设备卡片投送"),
                                ),
                        )
                        .when(devices.is_empty(), |el| {
                            el.child(ui_empty_state_card(
                                "暂无可投送的小米设备",
                                "请确认手机与电脑登录同一小米账号，并保持蓝牙与局域网开启",
                                false,
                                palette,
                            ))
                        })
                        .children(devices.iter().enumerate().map(|(idx, dev)| {
                            let dev_id_click = dev.id.clone();
                            let dev_id_drop = dev.id.clone();
                            let is_sending_here =
                                self.mishare_sending_target.as_deref() == Some(dev.id.as_str());
                            let active_pct = active_transfer.map(|t| t.pct());
                            let (btn_label, btn_variant) = if is_sending_here {
                                let lbl = match active_pct {
                                    Some(pct) if pct > 0 => format!("正在发送 {pct}%"),
                                    _ => "等待手机确认…".to_string(),
                                };
                                (lbl, ButtonVariant::Primary)
                            } else {
                                ("选择文件".to_string(), ButtonVariant::AccentTint)
                            };
                            let wifi_hint = if !dev.has_wlan() {
                                " · 蓝牙传输（连同一 Wi-Fi 更快）"
                            } else {
                                ""
                            };
                            let subtitle = if is_sending_here {
                                if let Some(tr) = active_transfer {
                                    format!(
                                        "正在投送: {} ({} / {}){wifi_hint}",
                                        tr.file_name,
                                        MiShareTransferView::format_bytes(tr.transferred_bytes),
                                        MiShareTransferView::format_bytes(tr.total_bytes),
                                    )
                                } else if let Some(ref busy) = self.busy_message {
                                    format!("{busy}{wifi_hint}")
                                } else {
                                    format!("正在向手机发起隔空互传请求…{wifi_hint}")
                                }
                            } else if dev.has_wlan() {
                                let ip_opt = dev.ip_addresses.first().map(String::as_str);
                                match (!dev.ssid.is_empty(), ip_opt) {
                                    (true, Some(ip)) => {
                                        format!("Wi-Fi: {} ({ip}) · 局域网高速直连", dev.ssid)
                                    }
                                    (false, Some(ip)) => format!("局域网 {ip} · 高速直连"),
                                    _ => "局域网高速直连就绪".to_string(),
                                }
                            } else if !dev.ssid.is_empty() {
                                format!(
                                    "当前在 Wi-Fi「{}」· 与本机连接同一 Wi-Fi 可开启高速直连",
                                    dev.ssid
                                )
                            } else {
                                "未在同一局域网 · 与本机连接同一 Wi-Fi 可开启高速直连".to_string()
                            };

                            div()
                                .id(("mishare-target", idx))
                                .w_full()
                                .px_5()
                                .py_3p5()
                                .rounded(px(14.0))
                                .overflow_hidden()
                                .bg(card_bg)
                                .border_1()
                                .border_color(if is_sending_here {
                                    hover_border
                                } else {
                                    palette.border.opacity(0.32)
                                })
                                .cursor_pointer()
                                .hover(move |s| s.border_color(hover_border))
                                .drag_over::<ExternalPaths>(|style, _, _, _| {
                                    style
                                        .bg(gpui::rgba(0x3478F618))
                                        .border_color(gpui::rgb(0x3478F6))
                                })
                                .on_drop(cx.listener(
                                    move |this, paths: &ExternalPaths, _window, cx| {
                                        this.selected_mishare_device_id = Some(dev_id_drop.clone());
                                        this.send_files_to_target(
                                            paths.paths().to_vec(),
                                            Some(dev_id_drop.clone()),
                                            cx,
                                        );
                                    },
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected_mishare_device_id = Some(dev_id_click.clone());
                                    this.pick_and_send_files(Some(dev_id_click.clone()), cx);
                                }))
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
                                        .gap_4()
                                        .child(device_model_image_element(dev, scale_factor))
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
                                                        .w_full()
                                                        .overflow_hidden()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_size(px(15.0))
                                                                .font_weight(
                                                                    gpui::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(palette.text_primary)
                                                                .child(dev.name.clone()),
                                                        )
                                                        .child(ui_channel_badge(
                                                            dev.channel_label(),
                                                            palette,
                                                        ))
                                                        .when_some(
                                                            dev.screen_state_label(),
                                                            |el, (scr_lbl, is_on)| {
                                                                el.child(ui_screen_state_badge(
                                                                    scr_lbl, is_on, palette,
                                                                ))
                                                            },
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .truncate()
                                                        .text_size(px(12.0))
                                                        .text_color(if is_sending_here {
                                                            rgb(0x3478F6).into()
                                                        } else {
                                                            palette.text_secondary
                                                        })
                                                        .child(subtitle),
                                                ),
                                        ),
                                )
                                .child(ui_button_label(
                                    btn_label,
                                    btn_variant,
                                    ButtonSize::Lg,
                                    !is_sending_here,
                                    palette,
                                ))
                        })),
                )
                // 2. Transfer Progress & History Section
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(ui_section_title(
                                    format!("传输记录 ({})", self.snapshot.transfers.len()),
                                    palette,
                                ))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            ui_button(
                                                "mishare-open-dl-dir-btn",
                                                "打开接收目录",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(move |_, _, _, _| {
                                                let _ = std::process::Command::new("xdg-open")
                                                    .arg(&header_dl_dir)
                                                    .spawn();
                                            })),
                                        )
                                        .when(!self.snapshot.transfers.is_empty(), |row| {
                                            row.child(
                                                ui_button(
                                                    "mishare-clear-transfers-btn",
                                                    "清空记录",
                                                    ButtonVariant::Subtle,
                                                    ButtonSize::Sm,
                                                    palette,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let client = this.client.clone();
                                                    this.snapshot
                                                        .transfers
                                                        .retain(|t| !t.is_complete);
                                                    cx.notify();
                                                    cx.spawn(async move |this, cx| {
                                                        let snap = cx
                                                            .background_executor()
                                                            .spawn(async move {
                                                                let _ = client
                                                                    .clear_mishare_transfers();
                                                                client.fetch_snapshot()
                                                            })
                                                            .await;
                                                        let _ = this.update(cx, |this, cx| {
                                                            this.snapshot = snap;
                                                            this.show_toast("已清空互传记录", cx);
                                                            cx.notify();
                                                        });
                                                    })
                                                    .detach();
                                                })),
                                            )
                                        }),
                                ),
                        )
                        .when(self.snapshot.transfers.is_empty(), |el| {
                            el.child(ui_empty_state_card(
                                "暂无互传传输记录",
                                "从手机投送文件或向设备发送文件后将在此显示",
                                true,
                                palette,
                            ))
                        })
                        .children(self.snapshot.transfers.iter().enumerate().map(
                            |(t_idx, tr)| {
                                let pct = tr.pct();
                                let dir_label = if tr.is_inbound {
                                    if tr.peer_device_name.is_empty() {
                                        "接收自手机".to_string()
                                    } else {
                                        format!("接收自 {}", tr.peer_device_name)
                                    }
                                } else if tr.peer_device_name.is_empty() {
                                    "发送至手机".to_string()
                                } else {
                                    format!("发送至 {}", tr.peer_device_name)
                                };
                                let chan_part = if tr.transport_channel.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", tr.transport_channel)
                                };
                                let time_part = if tr.time_label.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", tr.time_label)
                                };
                                let size_subtitle = if tr.is_complete {
                                    format!(
                                        "{dir_label} · {}{chan_part}{time_part}",
                                        MiShareTransferView::format_bytes(tr.total_bytes)
                                    )
                                } else if tr.transferred_bytes == 0 {
                                    format!(
                                        "{dir_label} · {}{chan_part} · 等待手机确认接收…",
                                        MiShareTransferView::format_bytes(tr.total_bytes)
                                    )
                                } else {
                                    format!(
                                        "{dir_label} · {} / {} ({pct}%){chan_part}",
                                        MiShareTransferView::format_bytes(tr.transferred_bytes),
                                        MiShareTransferView::format_bytes(tr.total_bytes),
                                    )
                                };
                                let dl_dir = crate::continuity::channel_rpc::resolve_download_dir();
                                let open_file_path = tr
                                    .file_path
                                    .clone()
                                    .unwrap_or_else(|| dl_dir.join(&tr.file_name));
                                let can_open_local =
                                    tr.is_complete && open_file_path.is_file();
                                let open_dir_path = open_file_path
                                    .parent()
                                    .map(|p| p.to_path_buf())
                                    .unwrap_or(dl_dir);

                                div()
                                    .id(("mishare-transfer-row", t_idx))
                                    .w_full()
                                    .px_4()
                                    .py_3()
                                    .rounded(px(12.0))
                                    .bg(card_bg)
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .w_full()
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
                                                    .child(ui_file_icon_box(
                                                        tr.icon_path.clone(),
                                                        palette,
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
                                                                    .w_full()
                                                                    .truncate()
                                                                    .text_size(px(14.0))
                                                                    .font_weight(
                                                                        gpui::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        palette.text_primary,
                                                                    )
                                                                    .child(
                                                                        tr.file_name.clone(),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .overflow_hidden()
                                                                    .flex()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .child(
                                                                        div()
                                                                            .truncate()
                                                                            .text_size(px(12.0))
                                                                            .text_color(
                                                                                palette
                                                                                    .text_secondary,
                                                                            )
                                                                            .child(size_subtitle),
                                                                    ),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .when(!tr.is_complete, |row| {
                                                        let progress_lbl =
                                                            if tr.transferred_bytes == 0 {
                                                                "等待确认…".to_string()
                                                            } else {
                                                                format!("传输中 {pct}%")
                                                            };
                                                        row.child(ui_status_pill(
                                                            progress_lbl,
                                                            PillTone::Accent,
                                                            palette,
                                                        ))
                                                    })
                                                    .when(can_open_local, |row| {
                                                        row.child(
                                                            ui_button(
                                                                ("mishare-row-open-file", t_idx),
                                                                "打开文件",
                                                                ButtonVariant::AccentTint,
                                                                ButtonSize::Md,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |_, _, _, _| {
                                                                    let _ = std::process::Command::new("xdg-open")
                                                                        .arg(&open_file_path)
                                                                        .spawn();
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            ui_button(
                                                                ("mishare-row-open-dir", t_idx),
                                                                "打开目录",
                                                                ButtonVariant::Subtle,
                                                                ButtonSize::Md,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |_, _, _, _| {
                                                                    let _ = std::process::Command::new("xdg-open")
                                                                        .arg(&open_dir_path)
                                                                        .spawn();
                                                                },
                                                            )),
                                                        )
                                                    })
                                                    .when(tr.is_complete && !can_open_local, |row| {
                                                        row.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .whitespace_nowrap()
                                                                .text_size(px(11.5))
                                                                .text_color(palette.text_muted)
                                                                .child("文件已移除"),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .when(!tr.is_complete, |row| {
                                        row.child(ui_progress_bar(pct, palette))
                                    })
                            },
                        )),
                ),
        )
    }
}
