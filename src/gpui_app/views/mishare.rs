//! `小米互传`视图：单层顶栏、在线设备拖拽投送面板与实时传输记录列表。

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_CAPTION, FONT_CAPTION_COMPACT, FONT_MD, FONT_TITLE, RADIUS_CARD_SM};
use gpui::{
    Context, ExternalPaths, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::*, px,
};

use crate::gpui_app::assets::device_model_image_sized;
use crate::gpui_app::backend::{DaemonClient, MiShareTransferView};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, HEADER_HEIGHT_PX, WIN_CONTROLS_SAFE_RIGHT_PX, WindowDragExt,
    card_bg as comp_card_bg, ui_button, ui_button_label, ui_danger_pill, ui_empty_state_card,
    ui_file_icon_box, ui_icon_button, ui_progress_bar, ui_section_title,
};
use crate::gpui_app::components::{reset_scroll, scroll_view};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{WorkspacePage, impl_page_services};
use gpui::{PathPromptOptions, Render, Window};
use std::path::PathBuf;

pub(crate) struct MiShareView {
    services: ViewServices,
    confirm: ConfirmGuard,
    last_account_generation: u64,
    selected_mishare_device_id: Option<String>,
    mishare_sending_target: Option<String>,
}
impl_page_services!(MiShareView);
impl MiShareView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let last_account_generation = services.runtime.read(cx).account_generation();
        let selected_mishare_device_id =
            services.snapshot(cx).devices.first().map(|d| d.id.clone());
        cx.observe(&services.runtime, |this, runtime, cx| {
            let gen = runtime.read(cx).account_generation();
            if gen != this.last_account_generation {
                this.last_account_generation = gen;
                this.selected_mishare_device_id = None;
                this.confirm.clear();
            }
            if this.selected_mishare_device_id.is_none() {
                this.selected_mishare_device_id = runtime
                    .read(cx)
                    .snapshot()
                    .devices
                    .first()
                    .map(|d| d.id.clone());
            }
            cx.notify();
        })
        .detach();
        Self {
            services,
            confirm: Default::default(),
            last_account_generation,
            selected_mishare_device_id,
            mishare_sending_target: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn selected_device_for_test(&self) -> Option<&str> {
        self.selected_mishare_device_id.as_deref()
    }
    pub(crate) fn pick_and_send_files(
        &mut self,
        target_override: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.busy_message(cx).is_some() {
            self.show_toast("当前已有隔空互传任务正在进行，请稍候", cx);
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        if target_override.is_some() {
            self.selected_mishare_device_id = target_override.clone();
        }
        let target = target_override.or_else(|| self.selected_mishare_device_id.clone());
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if !paths.is_empty() {
                    let _ = this.update(cx, |this, cx| {
                        this.send_files_to_target(paths, target, cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn send_files_to_target(
        &mut self,
        paths: Vec<PathBuf>,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        if self.busy_message(cx).is_some() {
            self.show_toast("当前已有隔空互传任务正在进行，请稍候", cx);
            return;
        }
        let target_effective = target
            .or_else(|| self.selected_mishare_device_id.clone())
            .or_else(|| self.snapshot(cx).devices.first().map(|d| d.id.clone()));
        self.mishare_sending_target = target_effective.clone();
        self.set_busy_message(
            Some(format!("正在发起 {} 个文件的隔空互传…", paths.len())),
            cx,
        );
        cx.notify();
        let client = self.client.clone();
        let snapshot_client = client.clone();
        cx.spawn(async move |this, cx| {
            let sent_res = cx
                .background_executor()
                .spawn(async move { client.send_mishare_files(&paths, target_effective.as_deref()) })
                .await;
            // 文件准备可能耗时很长，只在最终快照读取期间占有修订号租约。
            let Ok(command) = this.update(cx, |this, cx| this.begin_snapshot_command(cx)) else { return; };
            let snap = cx.background_executor()
                .spawn(async move { snapshot_client.fetch_snapshot() })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.mishare_sending_target = None;
                this.set_busy_message(None, cx);
                this.replace_snapshot(&command, snap, cx);
                match sent_res {
                    Ok(count) if count > 0 => {
                        this.show_toast(format!("已发起 {count} 个文件的隔空互传"), cx);
                    }
                    _ => {
                        this.show_toast("互传启动失败，请确认目标设备已点亮屏幕并开启小米互传", cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
impl WorkspacePage for MiShareView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        reset_scroll("mishare-view-scroll");
        cx.notify();
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(cx);
        self.show_toast("正在刷新状态", cx);
    }
}
impl Render for MiShareView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_mishare_view(
            palette,
            f32::from(window.bounds().size.width),
            window.scale_factor(),
            cx,
        )
    }
}

impl MiShareView {
    pub(crate) fn render_mishare_view(
        &self,
        palette: ThemePalette,
        window_width: f32,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let devices = &self.snapshot(cx).devices;
        let card_bg = comp_card_bg(palette);
        let drag_bg = palette.drag_over_bg;
        let snapshot = self.snapshot(cx);
        let active_transfer = snapshot.transfers.iter().find(|t| !t.is_complete);
        let header_dl_dir = PathBuf::from(&snapshot.mishare_save_dir);
        let compact = window_width < 880.0;
        let outer_px = if compact { px(20.0) } else { px(28.0) };
        let clear_confirming = self.confirm.as_deref() == Some("clear_mishare");
        let has_transfers = !self.snapshot(cx).transfers.is_empty();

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
                    .justify_between()
                    .gap_2()
                    .window_drag_area()
                    .child(
                        div()
                            .text_size(px(FONT_TITLE))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(palette.text_primary)
                            .child("小米互传"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                                    if let Err(err) = DaemonClient::open_local_path(&header_dl_dir) {
                                        this.show_toast(format!("打开接收目录失败：{err}"), cx);
                                    }
                                })),
                            )
                            .when(has_transfers, |row| {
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
                                            if !this.request_confirm("clear_mishare", cx) {
                                                return;
                                            }
                                            let client = this.client.clone();
                                            this.update_snapshot(cx, |snapshot| { snapshot.transfers.retain(|t| !t.is_complete); });
                                            cx.notify();
                                            let command = this.begin_snapshot_command(cx);
                                            cx.spawn(async move |this, cx| {
                                                let (result, snap) = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        let result = client.clear_mishare_transfers();
                                                        (result, client.fetch_snapshot())
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |this, cx| {
                                                    this.replace_snapshot(&command, snap, cx);
                                                    match result {
                                                        Ok(()) => this.show_toast("已清空互传记录", cx),
                                                        Err(err) => this.show_toast(format!("清空互传记录失败：{err}"), cx),
                                                    }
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
                                            let _ = this.request_confirm("clear_mishare", cx);
                                        })),
                                    )
                                }
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(scroll_view(
                        "mishare-view-scroll",
                        div()
                            .w_full()
                            .px(outer_px)
                            .pt_1()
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
                                        if !self.snapshot(cx).cross_device_flow_enabled {
                                            el.child(ui_empty_state_card(
                                                "跨设备流转已关闭",
                                                "在「设置 → 设备互联」中开启后即可向附近设备发送文件",
                                                true,
                                                palette,
                                            ))
                                        } else {
                                            el.child(ui_empty_state_card(
                                                "未发现可投送设备",
                                                "",
                                                true,
                                                palette,
                                            ))
                                        }
                                    })
                                    .children(devices.iter().enumerate().map(|(idx, dev)| {
                                        let dev_id_click = dev.id.clone();
                                        let dev_id_drop = dev.id.clone();
                                        let is_sending_here =
                                            self.mishare_sending_target.as_deref()
                                                == Some(dev.id.as_str());
                                        let active_pct = active_transfer.map(|t| t.pct());
                                        let (btn_label, btn_variant) = if is_sending_here {
                                            let lbl = match active_pct {
                                                Some(pct) if pct > 0 => format!("正在发送 {pct}%"),
                                                _ => "等待确认…".to_string(),
                                            };
                                            (lbl, ButtonVariant::Primary)
                                        } else {
                                            ("发送文件".to_string(), ButtonVariant::AccentTint)
                                        };
                                        let subtitle = if is_sending_here {
                                            if let Some(tr) = active_transfer {
                                                format!(
                                                    "{} ({} / {})",
                                                    tr.file_name,
                                                    MiShareTransferView::format_bytes(
                                                        tr.transferred_bytes
                                                    ),
                                                    MiShareTransferView::format_bytes(
                                                        tr.total_bytes
                                                    ),
                                                )
                                            } else if let Some(ref busy) = self.busy_message(cx) {
                                                busy.clone()
                                            } else {
                                                "正在发起请求…".to_string()
                                            }
                                        } else {
                                            dev.channel_label().to_string()
                                        };

                                        div()
                                            .id(("mishare-target", idx))
                                            .w_full()
                                            .px(if compact { px(14.0) } else { px(16.0) })
                                            .py_2p5()
                                            .rounded(px(RADIUS_CARD_SM))
                                            .overflow_hidden()
                                            .bg(if is_sending_here {
                                                palette.accent_bg
                                            } else {
                                                card_bg
                                            })
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .drag_over::<ExternalPaths>(move |style, _, _, _| {
                                                style.bg(drag_bg)
                                            })
                                            .on_drop(cx.listener(
                                                move |this, paths: &ExternalPaths, _window, cx| {
                                                    this.selected_mishare_device_id =
                                                        Some(dev_id_drop.clone());
                                                    this.send_files_to_target(
                                                        paths.paths().to_vec(),
                                                        Some(dev_id_drop.clone()),
                                                        cx,
                                                    );
                                                },
                                            ))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_mishare_device_id =
                                                    Some(dev_id_click.clone());
                                                this.pick_and_send_files(
                                                    Some(dev_id_click.clone()),
                                                    cx,
                                                );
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
                                                    .gap_3()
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
                                                                    .text_size(px(FONT_BODY_LG))
                                                                    .font_weight(
                                                                        gpui::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        palette.text_primary,
                                                                    )
                                                                    .child(dev.name.clone()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .w_full()
                                                                    .truncate()
                                                                    .text_size(px(FONT_CAPTION))
                                                                    .text_color(
                                                                        if is_sending_here {
                                                                            palette.accent
                                                                        } else {
                                                                            palette.text_secondary
                                                                        },
                                                                    )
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
                            // 2. 传输进度与历史记录区（无记录时不占空位）
                            .when(has_transfers, |col| {
                                col.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(ui_section_title("传输记录", palette))
                                        .children(self.snapshot(cx).transfers.iter().enumerate().map(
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
                                                        MiShareTransferView::format_bytes(
                                                            tr.total_bytes
                                                        )
                                                    )
                                                } else if tr.is_complete {
                                                    format!(
                                                        "{dir_label} · {}{time_part}",
                                                        MiShareTransferView::format_bytes(
                                                            tr.total_bytes
                                                        )
                                                    )
                                                } else if tr.transferred_bytes == 0 {
                                                    format!(
                                                        "{dir_label} · {}",
                                                        MiShareTransferView::format_bytes(
                                                            tr.total_bytes
                                                        )
                                                    )
                                                } else {
                                                    let speed = MiShareTransferView::format_speed(
                                                        tr.speed_bps,
                                                    );
                                                    let speed_part = if speed.is_empty() {
                                                        String::new()
                                                    } else {
                                                        format!(" · {speed}")
                                                    };
                                                    format!(
                                                        "{dir_label} · {} / {}{speed_part}",
                                                        MiShareTransferView::format_bytes(
                                                            tr.transferred_bytes
                                                        ),
                                                        MiShareTransferView::format_bytes(
                                                            tr.total_bytes
                                                        ),
                                                    )
                                                };
                                                let size_subtitle = if tr.is_complete {
                                                    size_subtitle
                                                } else {
                                                    format!("{size_subtitle} · {}", tr.phase_label())
                                                };
                                                let dl_dir =
                                                    PathBuf::from(&snapshot.mishare_save_dir);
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
                                                    .px_3p5()
                                                    .py_2p5()
                                                    .rounded(px(RADIUS_CARD_SM))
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
                                                                                    .text_size(px(FONT_MD))
                                                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                                    .text_color(palette.text_primary)
                                                                                    .child(tr.file_name.clone()),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .truncate()
                                                                                    .text_size(px(FONT_CAPTION))
                                                                                    .text_color(palette.text_secondary)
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
                                                                            tr.phase_label(),
                                                                            palette,
                                                                        ))
                                                                    })
                                                                    .when(
                                                                        is_active
                                                                            && tr.transferred_bytes
                                                                                == 0,
                                                                        |row| {
                                                                            row.child(
                                                                                div()
                                                                                    .flex_shrink_0()
                                                                                    .whitespace_nowrap()
                                                                                    .text_size(px(FONT_CAPTION_COMPACT))
                                                                                    .text_color(palette.text_muted)
                                                                                    .child(tr.phase_label()),
                                                                            )
                                                                        },
                                                                    )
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
                                                                                    if let Err(err) = DaemonClient::open_local_path(&open_file_path) {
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
                                                                                    if let Err(err) = DaemonClient::open_local_path(&open_dir_path) {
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
                                                                                .text_size(px(FONT_CAPTION_COMPACT))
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
                                                                                    this.update_snapshot(cx, |snapshot| { snapshot.transfers.retain(
                                                                                        |t| {
                                                                                            t.transfer_id
                                                                                                != transfer_id
                                                                                        },
                                                                                    ); });
                                                                                    cx.notify();
                                                                                    let command = this.begin_snapshot_command(cx);
                                                                                    cx.spawn(async move |this, cx| {
                                                                                        let (result, snap) = cx
                                                                                            .background_executor()
                                                                                            .spawn(async move {
                                                                                                let result = client.cancel_mishare_transfer(&transfer_id);
                                                                                                (result, client.fetch_snapshot())
                                                                                            })
                                                                                            .await;
                                                                                        let _ = this.update(cx, |this, cx| {
                                                                                            this.replace_snapshot(&command, snap, cx);
                                                                                            match result {
                                                                                                Ok(()) => this.show_toast("已取消互传任务", cx),
                                                                                                Err(err) => this.show_toast(format!("取消互传任务失败：{err}"), cx),
                                                                                            }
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
                                                                                    this.update_snapshot(cx, |snapshot| { snapshot.transfers.retain(
                                                                                        |t| {
                                                                                            t.transfer_id
                                                                                                != transfer_id
                                                                                        },
                                                                                    ); });
                                                                                    cx.notify();
                                                                                    let command = this.begin_snapshot_command(cx);
                                                                                    cx.spawn(async move |this, cx| {
                                                                                        let (result, snap) = cx
                                                                                            .background_executor()
                                                                                            .spawn(async move {
                                                                                                let result = client.remove_mishare_transfer(&transfer_id);
                                                                                                (result, client.fetch_snapshot())
                                                                                            })
                                                                                            .await;
                                                                                        let _ = this.update(cx, |this, cx| {
                                                                                            this.replace_snapshot(&command, snap, cx);
                                                                                            match result {
                                                                                                Ok(()) => this.show_toast("已删除互传记录", cx),
                                                                                                Err(err) => this.show_toast(format!("删除互传记录失败：{err}"), cx),
                                                                                            }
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
                                )
                            }),
                    ))
            )
    }
}
