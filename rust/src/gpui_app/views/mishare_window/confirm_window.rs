use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, BoxShadow, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, StatefulInteractiveElement, Styled, Window, div, img, point, prelude::*,
    px, rgb, rgba,
};

use super::{CloseMiShareWindow, file_type_icon_path};
use crate::gpui_app::backend::{DaemonClient, MiShareTransferView};
use crate::gpui_app::theme::{ThemeMode, ThemePalette};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmPhase {
    Confirming,
    Receiving {
        transferred_bytes: u64,
        total_bytes: u64,
        pct: u32,
    },
    Completed {
        saved_path: PathBuf,
    },
}

pub struct MiShareConfirmWindow {
    focus_handle: FocusHandle,
    client: DaemonClient,
    file_name: String,
    file_size: u64,
    size_label: String,
    sender_name: String,
    out_path: PathBuf,
    remaining_secs: u32,
    phase: ConfirmPhase,
    theme_mode: ThemeMode,
}

impl Focusable for MiShareConfirmWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MiShareConfirmWindow {
    pub fn new(
        file_name: String,
        file_size: u64,
        sender_name: String,
        out_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let client = DaemonClient::new();
        let size_label = MiShareTransferView::format_bytes(file_size);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                let mut stop_countdown = false;
                let alive = this
                    .update(cx, |this, cx| {
                        if this.phase != ConfirmPhase::Confirming {
                            stop_countdown = true;
                            return;
                        }
                        if this.remaining_secs > 1 {
                            this.remaining_secs -= 1;
                            cx.notify();
                        } else {
                            let _ = fs::write(&this.out_path, "reject");
                            cx.quit();
                        }
                    })
                    .is_ok();
                if !alive || stop_countdown {
                    break;
                }
            }
        })
        .detach();

        Self {
            focus_handle: cx.focus_handle(),
            client,
            file_name,
            file_size,
            size_label,
            sender_name,
            out_path,
            remaining_secs: 25,
            phase: ConfirmPhase::Confirming,
            theme_mode: ThemeMode::System,
        }
    }

    fn reject_and_quit(&self, cx: &mut Context<Self>) {
        if self.phase == ConfirmPhase::Confirming {
            let _ = fs::write(&self.out_path, "reject");
        }
        cx.quit();
    }

    fn accept_and_track_progress(&mut self, cx: &mut Context<Self>) {
        let _ = fs::write(&self.out_path, "accept");
        let total = self.file_size.max(1);
        self.phase = ConfirmPhase::Receiving {
            transferred_bytes: 0,
            total_bytes: total,
            pct: 0,
        };
        cx.notify();

        let poll_client = self.client.clone();
        let target_file = self.file_name.clone();
        let expected_size = self.file_size;
        let accepted_at = std::time::SystemTime::now();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let c = poll_client.clone();
                let snap = cx
                    .background_executor()
                    .spawn(async move { c.fetch_snapshot() })
                    .await;
                let dl_dir = crate::continuity::channel_rpc::resolve_download_dir();
                let candidate_path = dl_dir.join(&target_file);
                let file_ready_on_disk = fs::metadata(&candidate_path)
                    .ok()
                    .is_some_and(|m| {
                        (expected_size == 0 || m.len() >= expected_size)
                            && m.modified()
                                .ok()
                                .is_some_and(|t| t >= accepted_at - Duration::from_secs(2))
                    });

                let mut finished = false;
                let alive = this
                    .update(cx, |this, cx| {
                        if let Some(tr) = snap
                            .transfers
                            .iter()
                            .find(|t| t.file_name == target_file)
                            .or_else(|| snap.transfers.first())
                        {
                            if tr.is_complete || file_ready_on_disk {
                                this.phase = ConfirmPhase::Completed {
                                    saved_path: candidate_path.clone(),
                                };
                                finished = true;
                            } else {
                                this.phase = ConfirmPhase::Receiving {
                                    transferred_bytes: tr.transferred_bytes,
                                    total_bytes: tr.total_bytes.max(1),
                                    pct: tr.pct(),
                                };
                            }
                            cx.notify();
                        } else if file_ready_on_disk {
                            this.phase = ConfirmPhase::Completed {
                                saved_path: candidate_path.clone(),
                            };
                            finished = true;
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive || finished {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_close(&mut self, _: &CloseMiShareWindow, _window: &mut Window, cx: &mut Context<Self>) {
        self.reject_and_quit(cx);
    }
}

impl Render for MiShareConfirmWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(self.theme_mode, window.appearance());
        let win_bg = if palette.is_dark {
            rgb(0x1D1D20)
        } else {
            rgb(0xF5F6F8)
        };
        let card_bg = if palette.is_dark {
            rgb(0x26262B)
        } else {
            rgb(0xFFFFFF)
        };
        let subtle_btn_bg = if palette.is_dark {
            rgba(0xFFFFFF14)
        } else {
            rgb(0xEAECEF)
        };
        let subtle_btn_hover = if palette.is_dark {
            rgba(0xFFFFFF22)
        } else {
            rgb(0xDFE2E6)
        };
        let track_bg = if palette.is_dark {
            rgba(0xFFFFFF18)
        } else {
            rgba(0x00000012)
        };
        let icon_path = file_type_icon_path(&[PathBuf::from(&self.file_name)]);
        let sender_line = format!("来自「{}」· {}", self.sender_name, self.size_label);
        let title_str = match &self.phase {
            ConfirmPhase::Confirming => "小米互传 · 接收文件确认",
            ConfirmPhase::Receiving { .. } => "小米互传 · 正在接收文件",
            ConfirmPhase::Completed { .. } => "小米互传 · 接收完成",
        };

        let status_section = match &self.phase {
            ConfirmPhase::Confirming => div()
                .text_size(px(12.0))
                .text_color(rgb(0x3478F6))
                .child("是否接收并保存到本地下载目录？")
                .into_any_element(),
            ConfirmPhase::Receiving {
                transferred_bytes,
                total_bytes,
                pct,
            } => {
                let prog_text = format!(
                    "正在接收 · {} / {}",
                    MiShareTransferView::format_bytes(*transferred_bytes),
                    MiShareTransferView::format_bytes(*total_bytes)
                );
                let pct_text = format!("{pct}%");
                let fill_ratio = (*pct as f32 / 100.0).clamp(0.03, 1.0);
                div()
                    .w_full()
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
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(rgb(0x3478F6))
                                    .child(prog_text),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0x3478F6))
                                    .child(pct_text),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.0))
                            .rounded_full()
                            .bg(track_bg)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(rgb(0x3478F6))
                                    .w(gpui::relative(fill_ratio)),
                            ),
                    )
                    .into_any_element()
            }
            ConfirmPhase::Completed { .. } => div()
                .w_full()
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
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(palette.connected)
                                .child("✓ 接收完成 · 已保存至「下载」目录"),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(palette.connected)
                                .child("100%"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded_full()
                        .bg(track_bg)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w_full()
                                .rounded_full()
                                .bg(palette.connected),
                        ),
                )
                .into_any_element(),
        };

        let bottom_buttons = match &self.phase {
            ConfirmPhase::Confirming => {
                let reject_label = format!("拒绝 ({}s)", self.remaining_secs);
                div()
                    .w_full()
                    .px_4()
                    .pb_4()
                    .pt_2()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .child(
                        div()
                            .id("mishare-confirm-reject")
                            .whitespace_nowrap()
                            .px_5()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(subtle_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(subtle_btn_hover))
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reject_and_quit(cx);
                            }))
                            .child(reject_label),
                    )
                    .child(
                        div()
                            .id("mishare-confirm-accept")
                            .whitespace_nowrap()
                            .px_6()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(rgb(0x3478F6))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x2868E0)))
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xFFFFFF))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.accept_and_track_progress(cx);
                            }))
                            .child("接受"),
                    )
                    .into_any_element()
            }
            ConfirmPhase::Receiving { pct, .. } => {
                let status_btn = format!("正在接收 {pct}%…");
                div()
                    .w_full()
                    .px_4()
                    .pb_4()
                    .pt_2()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_3()
                    .child(
                        div()
                            .id("mishare-confirm-bg")
                            .whitespace_nowrap()
                            .px_4()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(subtle_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(subtle_btn_hover))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_secondary)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.quit();
                            }))
                            .child("后台接收"),
                    )
                    .child(
                        div()
                            .whitespace_nowrap()
                            .px_5()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(rgba(0x3478F624))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x3478F6))
                            .child(status_btn),
                    )
                    .into_any_element()
            }
            ConfirmPhase::Completed { saved_path } => {
                let file_to_open = saved_path.clone();
                let folder_to_open = saved_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(crate::continuity::channel_rpc::resolve_download_dir);
                div()
                    .w_full()
                    .px_4()
                    .pb_4()
                    .pt_2()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2p5()
                    .child(
                        div()
                            .id("mishare-open-folder")
                            .whitespace_nowrap()
                            .px_4()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(subtle_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(subtle_btn_hover))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                let _ = std::process::Command::new("xdg-open")
                                    .arg(&folder_to_open)
                                    .spawn();
                                cx.quit();
                            }))
                            .child("打开文件夹"),
                    )
                    .child(
                        div()
                            .id("mishare-open-file")
                            .whitespace_nowrap()
                            .px_4()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(subtle_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(subtle_btn_hover))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.text_primary)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                let _ = std::process::Command::new("xdg-open")
                                    .arg(&file_to_open)
                                    .spawn();
                                cx.quit();
                            }))
                            .child("打开文件"),
                    )
                    .child(
                        div()
                            .id("mishare-confirm-done")
                            .whitespace_nowrap()
                            .px_5()
                            .py_2()
                            .rounded(px(8.0))
                            .bg(rgb(0x3478F6))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x2868E0)))
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xFFFFFF))
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.quit();
                            }))
                            .child("完成"),
                    )
                    .into_any_element()
            }
        };

        div()
            .id("mishare-confirm-root")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::on_close))
            .size_full()
            .p(px(10.0))
            .child(
                div()
                    .size_full()
                    .rounded(px(16.0))
                    .bg(win_bg)
                    .border_1()
                    .border_color(if palette.is_dark {
                        rgba(0xFFFFFF18)
                    } else {
                        rgba(0x00000012)
                    })
                    .shadow(vec![BoxShadow {
                        color: rgba(0x00000030).into(),
                        blur_radius: px(20.0),
                        spread_radius: px(0.0),
                        offset: point(px(0.0), px(6.0)),
                        inset: false,
                    }])
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .child(
                        div()
                            .w_full()
                            .h(px(44.0))
                            .px_4()
                            .flex()
                            .items_center()
                            .justify_between()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.start_window_move();
                            })
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.text_primary)
                                    .child(title_str),
                            )
                            .child(
                                div()
                                    .id("mishare-confirm-close")
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded(px(7.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgba(0x88888820)))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(14.0))
                                    .text_color(palette.text_secondary)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reject_and_quit(cx);
                                    }))
                                    .child("✕"),
                            ),
                    )
                    .child(
                        div()
                            .mx_4()
                            .p_4()
                            .rounded(px(12.0))
                            .bg(card_bg)
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                img(icon_path)
                                    .w(px(52.0))
                                    .h(px(64.0))
                                    .flex_shrink_0()
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .w_full()
                                            .truncate()
                                            .text_size(px(15.0))
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(palette.text_primary)
                                            .child(self.file_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .truncate()
                                            .text_size(px(12.5))
                                            .text_color(palette.text_secondary)
                                            .child(sender_line),
                                    )
                                    .child(status_section),
                            ),
                    )
                    .child(bottom_buttons),
            )
    }
}
