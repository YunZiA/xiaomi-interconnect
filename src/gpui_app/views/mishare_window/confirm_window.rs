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
    /// 接收失败、进度长时间无响应或打开已接收路径失败时保留明确结果页，等待用户处理或手动关闭。
    Failed {
        reason: String,
        saved_path: Option<PathBuf>,
        save_dir: PathBuf,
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

    fn current_save_dir(&self) -> PathBuf {
        self.client.as_ref().map_or_else(
            TransferApi::default_save_dir,
            |client| client.transfer().save_dir(),
        )
    }

    fn enter_failed(
        &mut self,
        reason: String,
        saved_path: Option<PathBuf>,
        save_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.phase = ConfirmPhase::Failed {
            reason,
            saved_path,
            save_dir,
        };
        cx.notify();
    }

    /// 尝试打开本地文件或目录；失败时不静默关闭窗口，而是转入失败结果页展示原因与后续操作。
    fn open_path_or_fail(
        &mut self,
        target: &std::path::Path,
        saved_path: Option<PathBuf>,
        save_dir: PathBuf,
        close_on_ok: bool,
        cx: &mut Context<Self>,
    ) {
        if !target.exists() {
            let reason = match crate::i18n::current_locale() {
                crate::i18n::Locale::ZhCn => format!("目标路径不存在：{}", target.display()),
                crate::i18n::Locale::EnUs => {
                    format!("Target path does not exist: {}", target.display())
                }
            };
            self.enter_failed(reason, saved_path, save_dir, cx);
            return;
        }
        match SystemApi::open_local_path(target) {
            Ok(()) => {
                if close_on_ok {
                    self.close_window_or_quit(cx);
                }
            }
            Err(err) => {
                tracing::warn!(
                    ?err,
                    path = %target.display(),
                    "failed to open received MiShare path"
                );
                let reason = match crate::i18n::current_locale() {
                    crate::i18n::Locale::ZhCn => format!("无法打开目标路径：{err}"),
                    crate::i18n::Locale::EnUs => format!("Failed to open path: {err}"),
                };
                self.enter_failed(reason, saved_path, save_dir, cx);
            }
        }
    }

    /// 进程内模式优先唤起主窗口查看传输记录，否则回退打开接收目录。
    fn view_records(
        &mut self,
        save_dir: PathBuf,
        saved_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.in_process {
            let current = self.window_handle;
            let other_window = cx.windows().into_iter().find(|&w| w != current);
            if let Some(handle) = other_window {
                cx.defer(move |cx| {
                    cx.activate(true);
                    let _ = handle.update(cx, |_, window, _| {
                        window.activate_window();
                    });
                });
                return;
            }
        }
        self.open_path_or_fail(&save_dir, saved_path, save_dir.clone(), false, cx);
    }

    #[cfg(test)]
    pub(crate) fn phase_for_test(&self) -> &ConfirmPhase {
        &self.phase
    }

    #[cfg(test)]
    pub(crate) fn enter_failed_for_test(
        &mut self,
        reason: String,
        saved_path: Option<PathBuf>,
        save_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.enter_failed(reason, saved_path, save_dir, cx);
    }

    #[cfg(test)]
    pub(crate) fn open_completed_path_for_test(
        &mut self,
        path: PathBuf,
        save_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.phase = ConfirmPhase::Completed {
            saved_path: path.clone(),
        };
        self.open_path_or_fail(&path, Some(path.clone()), save_dir, true, cx);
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
                                let reason = tr
                                    .error
                                    .as_ref()
                                    .map(|err| err.to_string())
                                    .filter(|msg| !msg.trim().is_empty())
                                    .unwrap_or_else(|| match crate::i18n::current_locale() {
                                        crate::i18n::Locale::ZhCn => {
                                            format!("文件接收失败（{}）", tr.phase_label())
                                        }
                                        crate::i18n::Locale::EnUs => {
                                            format!("File receive failed ({})", tr.phase_label())
                                        }
                                    });
                                this.enter_failed(reason, None, dl_dir.clone(), cx);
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
                            let reason = crate::i18n::tr(
                                "接收进度已连续 60 秒无更新，可能已中断，请检查设备连接或接收目录",
                                "No transfer progress for 60 seconds. Check your device connection or receive folder.",
                            )
                            .to_string();
                            this.enter_failed(reason, None, dl_dir.clone(), cx);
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
        match self.phase.clone() {
            ConfirmPhase::Confirming => self.accept_and_track_progress(cx),
            ConfirmPhase::Receiving { .. } => {}
            ConfirmPhase::Completed { saved_path } => {
                let save_dir = saved_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.current_save_dir());
                self.open_path_or_fail(&saved_path, Some(saved_path.clone()), save_dir, true, cx);
            }
            ConfirmPhase::Failed {
                saved_path: Some(saved_path),
                save_dir,
                ..
            } => {
                self.open_path_or_fail(&saved_path, Some(saved_path.clone()), save_dir, true, cx);
            }
            ConfirmPhase::Failed {
                saved_path: None, ..
            } => {}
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
            ConfirmPhase::Failed { .. } => crate::i18n::tr("接收失败", "Receive Failed"),
        };
        window.set_window_title(&format!("{title_str} {headline}"));

        let sub_content = match &self.phase {
            ConfirmPhase::Confirming | ConfirmPhase::Completed { .. } => {
                let line = div()
                    .w_full()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_secondary);
                if self.network_switch {
                    line.truncate().child(crate::i18n::tr(
                        "上网可能中断，结束后将尝试恢复原网络",
                        "Internet may briefly disconnect and will attempt to restore afterward",
                    ))
                } else {
                    line.flex()
                        .items_center()
                        .gap_2()
                        .when(!self.sender_name.trim().is_empty(), |row| {
                            row.child(
                                div()
                                    .debug_selector(|| "mishare-confirm-sender".into())
                                    .min_w_0()
                                    .truncate()
                                    .child(self.sender_name.clone()),
                            )
                        })
                        .child(
                            div()
                                .debug_selector(|| "mishare-confirm-size".into())
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .child(self.size_label.clone()),
                        )
                }
                .into_any_element()
            }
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
            ConfirmPhase::Failed { reason, .. } => div()
                .debug_selector(|| "mishare-confirm-failed-reason".into())
                .w_full()
                .text_size(px(FONT_CAPTION))
                .text_color(palette.danger)
                .child(reason.clone())
                .into_any_element(),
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
                let file_for_folder = saved_path.clone();
                let folder_to_open = saved_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| self.current_save_dir());
                let folder_for_file = folder_to_open.clone();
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
                                this.open_path_or_fail(
                                    &folder_to_open,
                                    Some(file_for_folder.clone()),
                                    folder_to_open.clone(),
                                    true,
                                    cx,
                                );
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
                                this.open_path_or_fail(
                                    &file_to_open,
                                    Some(file_to_open.clone()),
                                    folder_for_file.clone(),
                                    true,
                                    cx,
                                );
                            })),
                        ),
                )
            }
            ConfirmPhase::Failed {
                saved_path,
                save_dir,
                ..
            } => {
                let dir_for_open = save_dir.clone();
                let saved_for_open_dir = saved_path.clone();
                let dir_for_records = save_dir.clone();
                let saved_for_records = saved_path.clone();
                let has_saved_path = saved_path.is_some();
                let retry_pair = saved_path.clone().map(|path| (path, save_dir.clone()));
                Some(
                    div()
                        .debug_selector(|| "mishare-confirm-failed-actions".into())
                        .w_full()
                        .px_4()
                        .pb_3p5()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            ui_button(
                                "mishare-failed-open-dir",
                                crate::i18n::tr("打开目录", "Open Folder"),
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .debug_selector(|| "mishare-failed-open-dir".into())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_path_or_fail(
                                    &dir_for_open,
                                    saved_for_open_dir.clone(),
                                    dir_for_open.clone(),
                                    false,
                                    cx,
                                );
                            })),
                        )
                        .child(
                            ui_button(
                                "mishare-failed-view-records",
                                crate::i18n::tr("查看记录", "View History"),
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .debug_selector(|| "mishare-failed-view-records".into())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.view_records(
                                    dir_for_records.clone(),
                                    saved_for_records.clone(),
                                    cx,
                                );
                            })),
                        )
                        .when_some(retry_pair, |row, (path, dir)| {
                            row.child(
                                ui_button(
                                    "mishare-failed-retry-open",
                                    crate::i18n::tr("重试打开", "Retry Open"),
                                    ButtonVariant::Primary,
                                    ButtonSize::Sm,
                                    palette,
                                )
                                .debug_selector(|| "mishare-failed-retry-open".into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_path_or_fail(
                                        &path,
                                        Some(path.clone()),
                                        dir.clone(),
                                        true,
                                        cx,
                                    );
                                })),
                            )
                        })
                        .child(
                            ui_button(
                                "mishare-failed-close",
                                crate::i18n::tr("关闭", "Close"),
                                if has_saved_path {
                                    ButtonVariant::Subtle
                                } else {
                                    ButtonVariant::Primary
                                },
                                ButtonSize::Sm,
                                palette,
                            )
                            .debug_selector(|| "mishare-failed-close".into())
                            .on_click(cx.listener(|this, _, _, cx| {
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
