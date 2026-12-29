//! 互传页的文件选择与任务操作。任务回调绑定传输 ID，筛选或重排后仍指向原文件。

use super::MiShareView;
use crate::application_api::{events::Domain, Business, MiShareSendMode, SystemApi};
use crate::gpui_app::store::Confirmable;
use crate::gpui_app::views::page::available_owner;
use crate::i18n::{current_locale, tr, Locale};
use gpui::{Context, PathPromptOptions};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub(super) enum TransferAction {
    Cancel(String),
    Remove(String),
    ClearHistory,
}

impl MiShareView {
    /// 暂存来自访达右键等外部入口的文件列表，并自动展开设备列表等待用户点选目标。
    pub(crate) fn stage_external_send_files(
        &mut self,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        // 其他程序送来的文件不能继承工作台内为另一批文件做出的选择。
        self.take_send_mode();
        let mut seen = HashSet::new();
        let mut valid_files = Vec::new();
        let mut dir_count = 0usize;

        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            if path.is_file() {
                valid_files.push(path);
            } else if path.is_dir() {
                dir_count += 1;
            }
        }

        if valid_files.is_empty() {
            self.pending_send_files.clear();
            let message = if dir_count > 0 {
                tr(
                    "小米互传暂不支持直接发送文件夹，请选择文件",
                    "MiShare does not support sending folders directly. Please select files.",
                )
            } else {
                tr("未找到可发送的本地文件", "No local files found to send")
            };
            self.show_toast(message, cx);
            cx.notify();
            return;
        }

        let file_count = valid_files.len();
        self.pending_send_files = valid_files;
        self.list.top();
        self.set_expanded(true, cx);
        if dir_count > 0 {
            self.show_toast(
                match current_locale() {
                    Locale::ZhCn => {
                        format!("已忽略 {dir_count} 个文件夹，请点击目标设备发送其余 {file_count} 个文件")
                    }
                    Locale::EnUs => format!(
                        "Ignored {dir_count} folder(s); click a device to send {file_count} file(s)"
                    ),
                },
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn clear_pending_send_files(&mut self, cx: &mut Context<Self>) {
        self.take_send_mode();
        self.pending_send_files.clear();
        cx.notify();
    }

    pub(crate) fn pick_and_send_files(
        &mut self,
        target_override: Option<String>,
        mode: MiShareSendMode,
        cx: &mut Context<Self>,
    ) {
        if self.busy_message(cx).is_some() {
            self.show_toast(tr("正在发起互传，请稍候", "Starting transfer, please wait"), cx);
            return;
        }
        self.direct_prompt = None;
        self.send_mode = mode;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: (mode != MiShareSendMode::Auto).then(|| tr("直连发送", "Send Directly").into()),
        });
        if target_override.is_some() {
            self.selected_mishare_device_id = target_override;
        }
        let target = self.selected_mishare_device_id.clone();
        let generation = self.last_account_generation;
        cx.notify();
        let prompt = cx.spawn(async move |this, cx| {
            let selection = rx.await;
            let _ = this.update(cx, |this, cx| {
                if mode != MiShareSendMode::Auto {
                    this.send_mode = MiShareSendMode::Auto;
                    cx.notify();
                }
                if generation == this.last_account_generation {
                    if let Ok(Ok(Some(paths))) = selection {
                        this.send_files_to_target(paths, target, mode, cx);
                    }
                }
            });
        });
        if mode == MiShareSendMode::Auto {
            prompt.detach();
        } else {
            self.direct_prompt = Some(prompt);
        }
    }

    pub(super) fn send_files_to_target(
        &mut self,
        paths: Vec<PathBuf>,
        target: Option<String>,
        mode: MiShareSendMode,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let profile = self.snapshot(cx).device_profile;
        if available_owner(profile, Business::Send).is_none() {
            self.show_toast(tr("发送身份未就绪", "The sending identity is not ready."), cx);
            return;
        }
        if matches!(mode, MiShareSendMode::P2pOnly { .. }) && !super::send_mode::offers_direct(profile) {
            self.show_toast(tr("当前发送身份仅使用局域网", "The sending identity uses LAN only."), cx);
            return;
        }
        if self.busy_message(cx).is_some() {
            self.show_toast(tr("正在发起互传，请稍候", "Starting transfer, please wait"), cx);
            return;
        }
        let target = match mode {
            MiShareSendMode::Auto => target
                .or_else(|| self.selected_mishare_device_id.clone())
                .or_else(|| super::default_mishare_device_id(&self.snapshot(cx).devices)),
            MiShareSendMode::P2pOnly { .. } => target,
        };
        self.mishare_sending_target = target.clone();
        self.set_busy_message(
            Some(match current_locale() {
                Locale::ZhCn => format!("正在发送 {} 个文件…", paths.len()),
                Locale::EnUs => format!("Sending {} file(s)…", paths.len()),
            }),
            cx,
        );
        cx.notify();
        let client = self.client.clone();
        let generation = self.last_account_generation;
        cx.spawn(async move |this, cx| {
            let result = client.transfer().send_files(target, paths, mode).await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.last_account_generation {
                    return;
                }
                this.mishare_sending_target = None;
                this.set_busy_message(None, cx);
                match result {
                    Ok(batch) => {
                        this.list.top();
                        let count = batch.ids.len();
                        let direct = mode != MiShareSendMode::Auto;
                        this.show_toast(
                            match (current_locale(), direct) {
                                (Locale::ZhCn, false) => format!("已发起 {count} 个文件的互传"),
                                (Locale::ZhCn, true) => format!("已发起 {count} 个文件的直连发送"),
                                (Locale::EnUs, false) => format!("Started sending {count} file(s)"),
                                (Locale::EnUs, true) => {
                                    format!("Started direct transfer of {count} file(s)")
                                }
                            },
                            cx,
                        );
                    }
                    Err(error) => this.report_error(tr("发起互传", "Send files"), error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_path(&self, path: &Path, label: &str, cx: &mut Context<Self>) {
        if let Err(err) = SystemApi::open_local_path(path) {
            self.show_toast(
                match current_locale() {
                    Locale::ZhCn => format!("打开{label}失败：{err}"),
                    Locale::EnUs => format!("Failed to open {label}: {err}"),
                },
                cx,
            );
        }
    }

    pub(super) fn run_action(&mut self, action: TransferAction, cx: &mut Context<Self>) {
        use TransferAction::*;
        if matches!(action, ClearHistory) && !self.request_confirm("clear_mishare", cx) {
            return;
        }
        self.update_snapshot(Domain::Transfer, cx, |snapshot| {
            snapshot.transfers.retain(|item| match &action {
                ClearHistory => !item.is_complete && !item.failed,
                Cancel(id) | Remove(id) => item.transfer_id != *id,
            });
        });
        cx.notify();
        let command = self.begin_snapshot_command(Domain::Transfer, cx);
        let client = self.client.clone();
        let generation = self.last_account_generation;
        cx.spawn(async move |this, cx| {
            let api = client.transfer();
            let (done_msg, fail_prefix, result) = match action {
                ClearHistory => (
                    tr("已清空互传记录", "Transfer history cleared"),
                    tr("清空互传记录", "Clear transfer history"),
                    api.clear().await,
                ),
                Cancel(id) => (
                    tr("已取消互传任务", "Transfer cancelled"),
                    tr("取消互传任务", "Cancel transfer"),
                    api.cancel(id).await,
                ),
                Remove(id) => (
                    tr("已删除互传记录", "Transfer removed"),
                    tr("删除互传记录", "Remove transfer"),
                    api.remove(id).await,
                ),
            };
            drop(command);
            let _ = this.update(cx, |this, cx| {
                if generation != this.last_account_generation {
                    return;
                }
                match result {
                    Ok(()) => this.show_toast(done_msg, cx),
                    Err(err) => {
                        this.refresh_now(Domain::Transfer, cx);
                        this.show_toast(
                            match current_locale() {
                                Locale::ZhCn => format!("{fail_prefix}失败：{err}"),
                                Locale::EnUs => format!("{fail_prefix} failed: {err}"),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}
