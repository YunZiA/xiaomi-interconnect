use crate::gpui_app::components::tokens::{FONT_BODY_COMPACT, FONT_BODY_LG, FONT_CAPTION};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, img, prelude::*, px,
};
#[cfg(not(target_os = "macos"))]
use gpui::MouseButton;

use super::{AcceptOrOpenMiShare, CloseMiShareWindow, file_type_icon_path};
use crate::application_api::{ConfirmationReply, AppClient, MiShareTransferView, SystemApi, TransferApi};
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, FocusScopeExt, WindowDragExt, ui_button, ui_progress_bar,
};
use crate::gpui_app::theme::ThemePalette;
#[cfg(not(target_os = "macos"))]
use crate::gpui_app::assets::sidebar_icon;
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
    client: Option<AppClient>,
    window_handle: gpui::AnyWindowHandle,
    in_process: bool,
    network_switch: bool,
    file_name: String,
    file_size: u64,
    size_label: String,
    sender_name: String,
    out_path: Option<PathBuf>,
    reply: Option<ConfirmationReply>,
    prompt_id: Option<String>,
    decision_sent: Arc<AtomicBool>,
    remaining_secs: u32,
    phase: ConfirmPhase,
}

impl Focusable for MiShareConfirmWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MiShareConfirmWindow {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        file_name: String,
        file_size: u64,
        sender_name: String,
        out_path: Option<PathBuf>,
        reply: Option<ConfirmationReply>,
        prompt_id: Option<String>,
        decision_sent: Arc<AtomicBool>,
        window_handle: gpui::AnyWindowHandle,
        in_process: bool,
        auto_accept: bool,
        network_switch: bool,
        client: Option<AppClient>,
        cx: &mut Context<Self>,
    ) -> Self {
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
            network_switch,
            file_name,
            file_size,
            size_label,
            sender_name,
            out_path,
            reply,
            prompt_id,
            decision_sent,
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
                                stop_countdown = true;
                                this.reject_and_quit(cx);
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
        if self.phase == ConfirmPhase::Confirming && !self.decision_sent.swap(true, Ordering::AcqRel)
        {
            if let Some(reply) = &self.reply {
                reply.decide(false);
            }
            if let Some(path) = &self.out_path {
                let _ = fs::write(path, "reject");
            }
            if let (Some(prompt_id), Some(client)) = (self.prompt_id.clone(), self.client.clone()) {
                cx.spawn(async move |this, cx| {
                    let _ = client
                        .transfer()
                        .reply_receive_prompt(prompt_id, false)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.close_window_or_quit(cx);
                    });
                })
                .detach();
                return;
            }
        }
        self.close_window_or_quit(cx);
    }

    fn accept_and_track_progress(&mut self, cx: &mut Context<Self>) {
        if self.decision_sent.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(reply) = &self.reply {
            if !reply.decide(true) {
                self.close_window_or_quit(cx);
                return;
            }
        }
        if let Some(path) = &self.out_path {
            let _ = fs::write(path, "accept");
        }
        if let (Some(prompt_id), Some(client)) = (self.prompt_id.clone(), self.client.clone()) {
            cx.spawn(async move |this, cx| {
                let decided = client
                    .transfer()
                    .reply_receive_prompt(prompt_id, true)
                    .await
                    .unwrap_or(false);
                let _ = this.update(cx, |this, cx| {
                    if !decided || this.network_switch {
                        this.close_window_or_quit(cx);
                        return;
                    }
                    let total = this.file_size.max(1);
                    this.phase = ConfirmPhase::Receiving {
                        transferred_bytes: 0,
                        total_bytes: total,
                        pct: 0,
                    };
                    cx.notify();
                    this.spawn_progress_tracker(cx);
                });
            })
            .detach();
            return;
        }
        if self.network_switch {
            self.close_window_or_quit(cx);
            return;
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
        let mut subscription = poll_client.as_ref()
            .map(|client| client.subscribe(crate::application_api::events::Domain::Transfer));
        let target_file = self.file_name.clone();
        let expected_size = self.file_size;
        let accepted_at = std::time::SystemTime::now();
        let accepted_ms = accepted_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        cx.spawn(async move |this, cx| {
            const PROGRESS_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
            let mut last_progress_at = std::time::Instant::now();
            let mut last_progress = 0;
            let mut tracked_transfer_id: Option<String> = None;
            let mut initial = true;
            loop {
                if let Some(changes) = &mut subscription {
                    if !initial {
                        let remaining = PROGRESS_IDLE_TIMEOUT.saturating_sub(last_progress_at.elapsed());
                        tokio::select! {
                            result = changes.changed() => {
                                if result.is_err() { break; }
                                cx.background_executor().timer(Duration::from_millis(50)).await;
                            }
                            _ = cx.background_executor().timer(remaining) => {}
                        }
                        if let (Some(id), Some(ids)) = (&tracked_transfer_id, changes.take_tasks()) {
                            if !ids.contains(id) && last_progress_at.elapsed() < PROGRESS_IDLE_TIMEOUT {
                                continue;
                            }
                        }
                    }
                    initial = false;
                } else {
                    // 独立辅助窗口没有进程内任务源，只能检查文件是否写完。
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                }
                let c = poll_client.clone();
                let tracked = tracked_transfer_id.clone();
                let transfers = if let Some(c) = c {
                    cx.background_executor()
                        .spawn(async move { Some(match tracked {
                            Some(id) => c.transfer().task(&id).into_iter().collect(),
                            None => c.transfer().list(),
                        }) })
                        .await
                } else {
                    None
                };
                let dl_dir = poll_client.as_ref().map_or_else(
                    TransferApi::default_save_dir,
                    |client| client.transfer().save_dir(),
                );
                let candidate_path = dl_dir.join(
                    std::path::Path::new(&target_file).file_name().unwrap_or_default()
                );
                let file_ready_on_disk = poll_client.is_none() && fs::metadata(&candidate_path)
                    .ok()
                    .is_some_and(|m| {
                        m.is_file() && (expected_size == 0 || m.len() >= expected_size)
                            && m.modified()
                                .ok()
                                .is_some_and(|t| t >= accepted_at - Duration::from_secs(2))
                    });

                let mut finished = false;
                let alive = this
                    .update(cx, |this, cx| {
                        if let Some(tr) = transfers.as_ref().and_then(|transfers| {
                            transfers
                                .iter()
                                .filter(|t| {
                                    t.is_inbound
                                        && t.file_name == target_file
                                        && (accepted_ms == 0 || t.start_time_ms >= accepted_ms - 5_000)
                                })
                                .filter(|t| tracked_transfer_id.as_ref().is_none_or(|id| &t.transfer_id == id))
                                .max_by_key(|t| t.start_time_ms)
                        }) {
                            if tr.failed {
                                finished = true;
                                this.close_window_or_quit(cx);
                                return;
                            }
                            if tr.transferred_bytes > 0 {
                                tracked_transfer_id = Some(tr.transfer_id.clone());
                            }
                            if tr.transferred_bytes > last_progress {
                                last_progress = tr.transferred_bytes;
                                last_progress_at = std::time::Instant::now();
                            }
                            if tr.is_complete {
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
                        } else if tracked_transfer_id.is_some() && transfers.is_some() {
                            // 主窗口取消任务后记录会消失，接收窗也应退出。
                            finished = true;
                            this.close_window_or_quit(cx);
                            return;
                        } else if poll_client.is_none() && file_ready_on_disk {
                            this.phase = ConfirmPhase::Completed {
                                saved_path: candidate_path.clone(),
                            };
                            finished = true;
                            cx.notify();
                        }
                        if !finished && last_progress_at.elapsed() >= PROGRESS_IDLE_TIMEOUT {
                            finished = true;
                            this.close_window_or_quit(cx);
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
                if let Err(err) = SystemApi::open_local_path(saved_path) {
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
        #[cfg(not(target_os = "macos"))]
        let (win_btn_bg, win_btn_hover, close_icon) = (
            palette.win_ctrl_bg,
            palette.win_ctrl_hover,
            sidebar_icon(if palette.is_dark {
                "window_close_dark.png"
            } else {
                "window_close.png"
            }),
        );
        let icon_path = file_type_icon_path(&[PathBuf::from(&self.file_name)]);
        let sender_line = if self.network_switch {
            crate::i18n::tr(
                "上网可能中断，结束后将尝试恢复原网络",
                "Internet may briefly disconnect and will attempt to restore afterward",
            )
            .into()
        } else {
            format!("{} · {}", self.sender_name, self.size_label)
        };
        let headline = if self.network_switch {
            crate::i18n::tr("允许临时切换 Wi-Fi？", "Allow temporary Wi-Fi switch?")
        } else {
            &self.file_name
        };
        let title_str = match &self.phase {
            ConfirmPhase::Confirming if self.network_switch => {
                crate::i18n::tr("网络切换", "Network Switch")
            }
            ConfirmPhase::Confirming => crate::i18n::tr("接收文件", "Receive File"),
            ConfirmPhase::Receiving { .. } => crate::i18n::tr("正在接收", "Receiving"),
            ConfirmPhase::Completed { .. } => crate::i18n::tr("接收完成", "Received"),
        };
        window.set_window_title(&format!("{title_str} · {headline}"));

        let sub_content = match &self.phase {
            ConfirmPhase::Confirming | ConfirmPhase::Completed { .. } => div()
                .w_full()
                .truncate()
                .text_size(px(FONT_CAPTION))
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
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(FONT_CAPTION))
                            .text_color(palette.text_secondary)
                            .child(prog_text),
                    )
                    .child(ui_progress_bar(*pct, palette))
                    .into_any_element()
            }
        };

        let bottom_actions = match &self.phase {
            ConfirmPhase::Confirming => {
                let reject_label = match crate::i18n::current_locale() {
                    crate::i18n::Locale::ZhCn => format!("拒绝 ({}s)", self.remaining_secs),
                    crate::i18n::Locale::EnUs => format!("Decline ({}s)", self.remaining_secs),
                };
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
                                if self.network_switch {
                                    crate::i18n::tr("仅允许这一次", "Allow Once")
                                } else {
                                    crate::i18n::tr("接受", "Accept")
                                },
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
                let folder_to_open = saved_path.parent().map(PathBuf::from).unwrap_or_else(|| {
                    self.client.as_ref().map_or_else(
                        TransferApi::default_save_dir,
                        |client| client.transfer().save_dir(),
                    )
                });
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
                                crate::i18n::tr("打开文件夹", "Open Folder"),
                                ButtonVariant::Subtle,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = SystemApi::open_local_path(&folder_to_open) {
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
                                crate::i18n::tr("打开文件", "Open File"),
                                ButtonVariant::Primary,
                                ButtonSize::Md,
                                palette,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = SystemApi::open_local_path(&file_to_open) {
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
            .focus_scope_with_context(30, "MiShareConfirm", cx)
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::on_close))
            .on_action(cx.listener(Self::on_accept_or_open))
            .size_full()
            .bg(palette.bg_canvas)
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_between()
            .child({
                let header = div()
                    .w_full()
                    .h(px(38.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between();
                #[cfg(target_os = "macos")]
                // 原生红绿灯右缘约在 72px 处，标题与绿灯之间留出和左侧相同的 12px。
                let header = header.pl(px(84.0)).pr_3p5();
                #[cfg(not(target_os = "macos"))]
                let header = header.px_3p5();
                let header = header.child(
                    div()
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_center()
                        .window_drag_area()
                        .child(
                            div()
                                .text_size(px(FONT_BODY_COMPACT))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(palette.text_primary)
                                .child(title_str),
                        ),
                );
                #[cfg(not(target_os = "macos"))]
                let header = header.child(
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
                );
                header
            })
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
                                    .text_size(px(FONT_BODY_LG))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(palette.text_primary)
                                    .child(headline.to_owned()),
                            )
                            .child(sub_content),
                    ),
            )
            .when_some(bottom_actions, |root, actions| root.child(actions))
    }
}
