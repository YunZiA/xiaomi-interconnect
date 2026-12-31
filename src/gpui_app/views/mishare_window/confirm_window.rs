//! 互传接收窗口持有确认结果与传输进度，独立弹窗和进程内弹窗共用同一套状态转换。

mod actions;
mod layout;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, FocusHandle, Focusable};

use crate::application_api::{
    AppClient, ConfirmationReply, MiShareTransferView, SystemApi, TransferApi,
};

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
    /// 通过 `text_setup` 单源实测验证后的界面字体；为 `None` 时保持 GPUI 默认系统字体。
    ui_font: Option<gpui::SharedString>,
    /// 按从左到右的操作位置复用，失败且可重试时有四个按钮。
    action_focus: [FocusHandle; 4],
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
            ui_font: crate::gpui_app::text_setup::ui_font_for_app(cx),
            action_focus: std::array::from_fn(|_| cx.focus_handle()),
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
}
