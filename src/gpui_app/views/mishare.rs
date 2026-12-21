//! `小米互传`视图：在线设备拖拽投送面板与实时传输记录列表。

use gpui::{
    Context, ExternalPaths, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px, rgb, transparent_black,
};

use crate::gpui_app::backend::MiShareTransferView;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, card_bg as comp_card_bg, ui_button, ui_button_label, ui_danger_pill,
    ui_empty_state_card, ui_file_icon_box, ui_icon_button, ui_progress_bar, ui_section_title,
    ui_status_pill,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, device_model_image_element, scroll_view};

impl InterconnectWorkspace {
    pub(crate) fn render_mishare_view(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let devices = &self.snapshot.devices;
        let scale_factor = self.window_scale_factor;
        let card_bg = comp_card_bg(palette);
        let active_border: gpui::Hsla = rgb(0x3478F6).into();
        let active_transfer = self.snapshot.transfers.iter().find(|t| !t.is_complete);
        let header_dl_dir = crate::host::config::resolve_download_dir();
        let compact = self.window_width < 880.0;
        let clear_confirming = self.confirm_token.as_deref() == Some("clear_mishare");

        scroll_view(
            "mishare-view-scroll",
            div()
                .w_full()
                .px(if compact { px(20.0) } else { px(28.0) })
                .pt_2()
                .pb_6()
                .gap_4()
                // 1. 投送目标设备区（支持整卡点击选文件或外部拖入投送）
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .when(devices.is_empty(), |el| {
                            if !self.snapshot.cross_device_flow_enabled {
                                el.child(ui_empty_state_card(
                                    "跨设备流转已关闭",
                                    "在「设置 → 设备互联」中开启后即可向附近设备发送文件",
                                    true,
                                    palette,
                                ))
                            } else {
                                el.child(ui_empty_state_card("未发现可投送设备", "", true, palette))
                            }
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
                                    _ => "等待确认…".to_string(),
                                };
                                (lbl, ButtonVariant::Primary)
                            } else {
                                ("选择文件".to_string(), ButtonVariant::AccentTint)
                            };
                            let subtitle = if is_sending_here {
                                if let Some(tr) = active_transfer {
                                    format!(
                                        "{} ({} / {})",
                                        tr.file_name,
                                        MiShareTransferView::format_bytes(tr.transferred_bytes),
                                        MiShareTransferView::format_bytes(tr.total_bytes),
                                    )
                                } else if let Some(ref busy) = self.busy_message {
                                    busy.clone()
                                } else {
                                    "正在发起请求…".to_string()
                                }
                            } else {
                                format!("{}  ·  点击或拖拽文件投送", dev.channel_label())
                            };

                            div()
                                .id(("mishare-target", idx))
                                .w_full()
                                .px(if compact { px(14.0) } else { px(18.0) })
                                .py_3()
                                .rounded(px(12.0))
                                .overflow_hidden()
                                .bg(card_bg)
                                .border_1()
                                .border_color(if is_sending_here {
                                    active_border
                                } else {
                                    transparent_black()
                                })
                                .cursor_pointer()
                                .hover(move |s| s.bg(palette.surface_hover))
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
                                        .gap_3p5()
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
                                                        .truncate()
                                                        .text_size(px(14.5))
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(palette.text_primary)
                                                        .child(dev.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .truncate()
                                                        .text_size(px(12.0))
                                                        .text_color(if is_sending_here {
                                                            palette.accent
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
                                    ButtonSize::Sm,
                                    !is_sending_here,
                                    palette,
                                ))
                        })),
                )
                // 2. 传输进度与历史记录区
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(ui_section_title("传输记录", palette))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            ui_button(
                                                "mishare-open-dl-dir-btn",
                                                "接收目录",
                                                ButtonVariant::Subtle,
                                                ButtonSize::Sm,
                                                palette,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(err) =
                                                    crate::host::file_manager::open_path(
                                                        &header_dl_dir,
                                                    )
                                                {
                                                    this.show_toast(
                                                        format!("打开接收目录失败：{err}"),
                                                        cx,
                                                    );
                                                }
                                            })),
                                        )
                                        .when(!self.snapshot.transfers.is_empty(), |row| {
                                            if clear_confirming {
                                                row.child(
                                                    ui_button(
                                                        "mishare-clear-transfers-btn",
                                                        "确认清空",
                                                        ButtonVariant::DangerTint,
                                                        ButtonSize::Sm,
                                                        palette,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if !this
                                                            .request_confirm("clear_mishare", cx)
                                                        {
                                                            return;
                                                        }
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
                                                            let _ =
                                                                this.update(cx, |this, cx| {
                                                                    this.snapshot = snap;
                                                                    this.show_toast(
                                                                        "已清空互传记录",
                                                                        cx,
                                                                    );
                                                                    cx.notify();
                                                                });
                                                        })
                                                        .detach();
                                                    })),
                                                )
                                            } else {
                                                row.child(
                                                    ui_icon_button(
                                                        "mishare-clear-transfers-btn",
                                                        "icons/trash.svg",
                                                        palette.text_secondary,
                                                        palette,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let _ = this
                                                            .request_confirm("clear_mishare", cx);
                                                    })),
                                                )
                                            }
                                        }),
                                ),
                        )
                        .when(self.snapshot.transfers.is_empty(), |el| {
                            el.child(ui_empty_state_card("暂无传输记录", "", true, palette))
                        })
                        .children(self.snapshot.transfers.iter().enumerate().map(
                            |(t_idx, tr)| {
                                let pct = tr.pct();
                                let is_active = !tr.is_complete && !tr.failed;
                                let dir_label = if tr.is_inbound {
                                    if tr.peer_device_name.is_empty() {
                                        "接收".to_string()
                                    } else {
                                        tr.peer_device_name.clone()
                                    }
                                } else if tr.peer_device_name.is_empty() {
                                    "发送".to_string()
                                } else {
                                    tr.peer_device_name.clone()
                                };
                                let time_part = if tr.time_label.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", tr.time_label)
                                };
                                let size_subtitle = if tr.failed {
                                    format!(
                                        "{dir_label} · {}",
                                        MiShareTransferView::format_bytes(tr.total_bytes)
                                    )
                                } else if tr.is_complete {
                                    format!(
                                        "{dir_label} · {}{time_part}",
                                        MiShareTransferView::format_bytes(tr.total_bytes)
                                    )
                                } else if tr.transferred_bytes == 0 {
                                    format!(
                                        "{dir_label} · {}",
                                        MiShareTransferView::format_bytes(tr.total_bytes)
                                    )
                                } else {
                                    let speed = MiShareTransferView::format_speed(tr.speed_bps);
                                    let speed_part = if speed.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" · {speed}")
                                    };
                                    format!(
                                        "{dir_label} · {} / {}{speed_part}",
                                        MiShareTransferView::format_bytes(tr.transferred_bytes),
                                        MiShareTransferView::format_bytes(tr.total_bytes),
                                    )
                                };
                                let dl_dir = crate::host::config::resolve_download_dir();
                                let open_file_path = tr
                                    .file_path
                                    .clone()
                                    .unwrap_or_else(|| dl_dir.join(&tr.file_name));
                                let can_open_local = tr.is_complete && open_file_path.is_file();
                                let open_dir_path = open_file_path
                                    .parent()
                                    .map(|p| p.to_path_buf())
                                    .unwrap_or(dl_dir);

                                div()
                                    .id(("mishare-transfer-row", t_idx))
                                    .w_full()
                                    .px_4()
                                    .py_2p5()
                                    .rounded(px(12.0))
                                    .bg(card_bg)
                                    .overflow_hidden()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w_full()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .flex()
                                                    .items_center()
                                                    .gap_3()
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
                                                            .gap_0p5()
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .truncate()
                                                                    .text_size(px(13.5))
                                                                    .font_weight(
                                                                        gpui::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        palette.text_primary,
                                                                    )
                                                                    .child(tr.file_name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .truncate()
                                                                    .text_size(px(12.0))
                                                                    .text_color(
                                                                        palette.text_secondary,
                                                                    )
                                                                    .child(size_subtitle),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .when(tr.failed, |row| {
                                                        row.child(ui_danger_pill(
                                                            "传输失败",
                                                            palette,
                                                        ))
                                                    })
                                                    .when(is_active, |row| {
                                                        let progress_lbl =
                                                            if tr.transferred_bytes == 0 {
                                                                "等待确认…".to_string()
                                                            } else {
                                                                format!("传输中 {pct}%")
                                                            };
                                                        row.child(ui_status_pill(
                                                            progress_lbl,
                                                            palette,
                                                        ))
                                                    })
                                                    .when(can_open_local, |row| {
                                                        row.child(
                                                            ui_button(
                                                                ("mishare-row-open-file", t_idx),
                                                                "打开",
                                                                ButtonVariant::AccentTint,
                                                                ButtonSize::Sm,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if let Err(err) = crate::host::file_manager::open_path(&open_file_path) {
                                                                        this.show_toast(
                                                                            format!("打开文件失败：{err}"),
                                                                            cx,
                                                                        );
                                                                    }
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            ui_button(
                                                                ("mishare-row-open-dir", t_idx),
                                                                "目录",
                                                                ButtonVariant::Subtle,
                                                                ButtonSize::Sm,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if let Err(err) = crate::host::file_manager::open_path(&open_dir_path) {
                                                                        this.show_toast(
                                                                            format!("打开目录失败：{err}"),
                                                                            cx,
                                                                        );
                                                                    }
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
                                                                .child("已移除"),
                                                        )
                                                    })
                                                    .when(is_active, |row| {
                                                        let client = self.client.clone();
                                                        let transfer_id = tr.transfer_id.clone();
                                                        row.child(
                                                            ui_icon_button(
                                                                ("mishare-row-cancel", t_idx),
                                                                "icons/close.svg",
                                                                palette.text_secondary,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    let client = client.clone();
                                                                    let transfer_id =
                                                                        transfer_id.clone();
                                                                    this.snapshot.transfers.retain(
                                                                        |t| {
                                                                            t.transfer_id
                                                                                != transfer_id
                                                                        },
                                                                    );
                                                                    cx.notify();
                                                                    cx.spawn(async move |this, cx| {
                                                                        let snap = cx
                                                                            .background_executor()
                                                                            .spawn(async move {
                                                                                let _ = client.cancel_mishare_transfer(&transfer_id);
                                                                                client.fetch_snapshot()
                                                                            })
                                                                            .await;
                                                                        let _ = this.update(cx, |this, cx| {
                                                                            this.snapshot = snap;
                                                                            this.show_toast("已取消互传任务", cx);
                                                                            cx.notify();
                                                                        });
                                                                    })
                                                                    .detach();
                                                                },
                                                            )),
                                                        )
                                                    })
                                                    .when(tr.is_complete || tr.failed, |row| {
                                                        let client = self.client.clone();
                                                        let transfer_id = tr.transfer_id.clone();
                                                        row.child(
                                                            ui_icon_button(
                                                                ("mishare-row-delete", t_idx),
                                                                "icons/trash.svg",
                                                                palette.text_secondary,
                                                                palette,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    let client = client.clone();
                                                                    let transfer_id =
                                                                        transfer_id.clone();
                                                                    this.snapshot.transfers.retain(
                                                                        |t| {
                                                                            t.transfer_id
                                                                                != transfer_id
                                                                        },
                                                                    );
                                                                    cx.notify();
                                                                    cx.spawn(async move |this, cx| {
                                                                        let snap = cx
                                                                            .background_executor()
                                                                            .spawn(async move {
                                                                                let _ = client.remove_mishare_transfer(&transfer_id);
                                                                                client.fetch_snapshot()
                                                                            })
                                                                            .await;
                                                                        let _ = this.update(cx, |this, cx| {
                                                                            this.snapshot = snap;
                                                                            this.show_toast("已删除互传记录", cx);
                                                                            cx.notify();
                                                                        });
                                                                    })
                                                                    .detach();
                                                                },
                                                            )),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .when(is_active, |row| {
                                        row.child(ui_progress_bar(pct, palette))
                                    })
                            },
                        )),
                ),
        )
    }
}
