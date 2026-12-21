use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, StatefulInteractiveElement, Styled, Window, div, img, prelude::*, px,
    rgba,
};

use super::{AcceptOrOpenMiShare, CloseMiShareWindow, file_type_icon_path};
use crate::gpui_app::backend::{DaemonClient, MiShareTransferView};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, FocusScopeExt, WindowDragExt, ui_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::sidebar_icon;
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
    client: Option<DaemonClient>,
    window_handle: gpui::AnyWindowHandle,
    in_process: bool,
    file_name: String,
    file_size: u64,
    size_label: String,
    sender_name: String,
    out_path: Option<PathBuf>,
    remaining_secs: u32,
    phase: ConfirmPhase,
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
        out_path: Option<PathBuf>,
        window_handle: gpui::AnyWindowHandle,
        in_process: bool,
        auto_accept: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let client = DaemonClient::try_new();
        let size_label = MiShareTransferView::format_bytes(file_size);
        let initial_phase = if auto_accept {
            ConfirmPhase::Receiving {
                transferred_bytes: 0,
                total_bytes: file_size.max(1),
                pct: 0,
            }
        } else {
            ConfirmPhase::Confirming
        };
        let win = Self {
            focus_handle: cx.focus_handle(),
            client,
            window_handle,
            in_process,
            file_name,
            file_size,
            size_label,
            sender_name,
            out_path,
            remaining_secs: 25,
            phase: initial_phase,
        };
        if auto_accept {
            win.spawn_progress_tracker(cx);
        } else {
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
                                if let Some(path) = &this.out_path {
                                    let _ = fs::write(path, "reject");
                                }
                                stop_countdown = true;
                                this.close_window_or_quit(cx);
                            }
                        })
                        .is_ok();
                    if !alive || stop_countdown {
                        break;
                    }
                }
            })
            .detach();
        }
        win
    }

    /// 关闭当前确认窗口：在主进程内运行时仅移除当前弹窗，独立子进程模式下退出子进程。
    fn close_window_or_quit(&self, cx: &mut Context<Self>) {
        if self.in_process {
            let handle = self.window_handle;
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| {
                    window.remove_window();
                });
            });
        } else {
            cx.quit();
        }
    }

    fn reject_and_quit(&self, cx: &mut Context<Self>) {
        if self.phase == ConfirmPhase::Confirming {
            if let Some(path) = &self.out_path {
                let _ = fs::write(path, "reject");
            }
        }
        self.close_window_or_quit(cx);
    }

    fn accept_and_track_progress(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = &self.out_path {
            let _ = fs::write(path, "accept");
        }
        let total = self.file_size.max(1);
        self.phase = ConfirmPhase::Receiving {
            transferred_bytes: 0,
            total_bytes: total,
            pct: 0,
        };
        cx.notify();
        self.spawn_progress_tracker(cx);
    }

    fn spawn_progress_tracker(&self, cx: &mut Context<Self>) {
        let poll_client = self.client.clone();
        let target_file = self.file_name.clone();
        let expected_size = self.file_size;
        let accepted_at = std::time::SystemTime::now();
        let accepted_ms = accepted_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let c = poll_client.clone();
                let snap = if let Some(c) = c {
                    Some(
                        cx.background_executor()
                            .spawn(async move { c.fetch_snapshot() })
                            .await,
                    )
                } else {
                    None
                };
                let dl_dir = crate::host::config::resolve_download_dir();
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
                        if let Some(tr) = snap.as_ref().and_then(|s| {
                            s.transfers
                                .iter()
                                .filter(|t| {
                                    t.is_inbound
                                        && t.file_name == target_file
                                        && (accepted_ms == 0 || t.start_time_ms >= accepted_ms - 5_000)
                                })
                                .max_by_key(|t| t.start_time_ms)
                        }) {
                            if tr.failed {
                                finished = true;
                                this.close_window_or_quit(cx);
                                return;
                            }
                            if tr.is_complete || file_ready_on_disk {
                                let saved_path = tr
                                    .file_path
                                    .clone()
                                    .unwrap_or_else(|| candidate_path.clone());
                                this.phase = ConfirmPhase::Completed { saved_path };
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

    fn on_accept_or_open(
        &mut self,
        _: &AcceptOrOpenMiShare,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.phase {
            ConfirmPhase::Confirming => self.accept_and_track_progress(cx),
            ConfirmPhase::Receiving { .. } => {}
            ConfirmPhase::Completed { saved_path } => {
                if let Err(err) = crate::host::file_manager::open_path(saved_path) {
                    tracing::warn!(
                        ?err,
                        path = %saved_path.display(),
                        "failed to open received MiShare file"
                    );
                }
                self.close_window_or_quit(cx);
            }
        }
    }
}

impl Render for MiShareConfirmWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette =
            ThemePalette::resolve(crate::gpui_app::theme::current_theme_mode(), window.appearance());
        let win_btn_bg = palette.win_ctrl_bg;
        let win_btn_hover = palette.win_ctrl_hover;
        let track_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgba(0x00000012).into()
        };
        let close_icon = sidebar_icon(if palette.is_dark {
            "window_close_dark.png"
        } else {
            "window_close.png"
        });
        let icon_path = file_type_icon_path(&[PathBuf::from(&self.file_name)]);
        let sender_line = format!("{} · {}", self.sender_name, self.size_label);
        let title_str = match &self.phase {
            ConfirmPhase::Confirming => "接收文件",
            ConfirmPhase::Receiving { .. } => "正在接收",
            ConfirmPhase::Completed { .. } => "接收完成",
        };
        window.set_window_title(&format!("{title_str} · {}", self.file_name));

        let sub_content = match &self.phase {
            ConfirmPhase::Confirming | ConfirmPhase::Completed { .. } => div()
                .w_full()
                .truncate()
                .text_size(px(12.0))
                .text_color(palette.text_secondary)
                .child(sender_line)
                .into_any_element(),
            ConfirmPhase::Receiving {
                transferred_bytes,
                total_bytes,
                pct,
            } => {
                let prog_text = format!(
                    "{} / {} ({pct}%)",
                    MiShareTransferView::format_bytes(*transferred_bytes),
                    MiShareTransferView::format_bytes(*total_bytes)
                );
                let fill_ratio = (*pct as f32 / 100.0).clamp(0.03, 1.0);
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(palette.text_secondary)
                            .child(prog_text),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(5.0))
                            .rounded_full()
                            .bg(track_bg)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(palette.accent)
                                    .w(gpui::relative(fill_ratio)),
                            ),
                    )
                    .into_any_element()
            }
        };

        let bottom_actions = match &self.phase {
            ConfirmPhase::Confirming => {
                let reject_label = format!("拒绝 ({}s)", self.remaining_secs);
                Some(
                    div()
                        .w_full()
                        .px_4()
                        .pb_3p5()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            ui_button(
                                "mishare-confirm-reject",
                                reject_label,
                                ButtonVariant::Subtle,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reject_and_quit(cx);
                            })),
                        )
                        .child(
                            ui_button(
                                "mishare-confirm-accept",
                                "接受",
                                ButtonVariant::Primary,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.accept_and_track_progress(cx);
                            })),
                        ),
                )
            }
            ConfirmPhase::Receiving { .. } => None,
            ConfirmPhase::Completed { saved_path } => {
                let file_to_open = saved_path.clone();
                let folder_to_open = saved_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(crate::host::config::resolve_download_dir);
                Some(
                    div()
                        .w_full()
                        .px_4()
                        .pb_3p5()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            ui_button(
                                "mishare-open-folder",
                                "打开文件夹",
                                ButtonVariant::Subtle,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) =
                                    crate::host::file_manager::open_path(&folder_to_open)
                                {
                                    tracing::warn!(
                                        ?err,
                                        path = %folder_to_open.display(),
                                        "failed to open MiShare receive folder"
                                    );
                                }
                                this.close_window_or_quit(cx);
                            })),
                        )
                        .child(
                            ui_button(
                                "mishare-open-file",
                                "打开文件",
                                ButtonVariant::Primary,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) =
                                    crate::host::file_manager::open_path(&file_to_open)
                                {
                                    tracing::warn!(
                                        ?err,
                                        path = %file_to_open.display(),
                                        "failed to open received MiShare file"
                                    );
                                }
                                this.close_window_or_quit(cx);
                            })),
                        ),
                )
            }
        };

        div()
            .id("mishare-confirm-root")
            .key_context("MiShareConfirm")
            .focus_scope(30, cx)
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::on_close))
            .on_action(cx.listener(Self::on_accept_or_open))
            .size_full()
            .bg(palette.bg_canvas)
            .border_1()
            .border_color(palette.border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .child(
                div()
                    .w_full()
                    .h(px(38.0))
                    .px_3p5()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_center()
                            .window_drag_area()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(title_str),
                            ),
                    )
                    .child(
                        div()
                            .id("mishare-confirm-close")
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded_full()
                            .bg(win_btn_bg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(win_btn_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reject_and_quit(cx);
                            }))
                            .child(
                                img(close_icon)
                                    .w(px(14.0))
                                    .h(px(14.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_3p5()
                    .child(
                        img(icon_path)
                            .w(px(40.0))
                            .h(px(48.0))
                            .flex_shrink_0()
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(self.file_name.clone()),
                            )
                            .child(sub_content),
                    ),
            )
            .when_some(bottom_actions, |root, actions| root.child(actions))
    }
}
