//! 诊断页的日志子视图。只在可见且未暂停时轮询，关闭页面或开始写操作立即取消旧订阅。
mod layout;
mod presentation;
#[cfg(all(test, debug_assertions))]
mod tests;

use super::{ControlCenterModal, TextInput, TextInputEvent, WorkspacePage};
use crate::application_api::{LogLevel, LogReport, LogRole, LogSettings};
use crate::gpui_app::{components::reset_scroll, store::Confirmable};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{AppContext, Context, Entity, PathPromptOptions, Task, Window};
use presentation::Line;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    Business,
    Severity,
    Role,
    Logging,
    Retention,
}

#[derive(Clone, Copy)]
enum Action {
    Save(LogSettings),
    Clear,
}

pub(super) struct LogPanel {
    pub(super) open: bool,
    search: Entity<TextInput>,
    picker: Option<Picker>,
    expanded: Option<String>,
    business: Option<&'static str>,
    role: Option<LogRole>,
    severity: LogLevel,
    report: LogReport,
    lines: Vec<Line>,
    page: usize,
    paused: bool,
    loading: bool,
    failed: bool,
    writing: bool,
    pub(super) exporting: bool,
    subscription: Option<Task<()>>,
}

impl LogPanel {
    pub(super) fn new(cx: &mut Context<ControlCenterModal>) -> Self {
        let search = cx.new(|cx| {
            TextInput::new_localized(
                cx,
                || tr("搜索事件、模块或追踪号", "Search events, modules, or trace IDs"),
                false,
            )
            .with_horizontal_scroll()
            .with_tab_index(1)
        });
        cx.subscribe(&search, |this, _, _: &TextInputEvent, cx| {
            this.logs.page = 0;
            this.logs.expanded = None;
            cx.notify();
        })
        .detach();
        Self {
            open: false,
            search,
            picker: None,
            expanded: None,
            business: None,
            role: None,
            severity: LogLevel::Auto,
            report: LogReport::default(),
            lines: Vec::new(),
            page: 0,
            paused: false,
            loading: false,
            failed: false,
            writing: false,
            exporting: false,
            subscription: None,
        }
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.picker = None;
        self.expanded = None;
        self.subscription = None;
        self.lines.clear();
        self.report = LogReport::default();
        self.page = 0;
        self.paused = false;
    }

    fn replace(&mut self, report: LogReport, lines: Vec<Line>) {
        self.failed = false;
        self.report = report;
        self.lines = lines;
    }
}

impl ControlCenterModal {
    pub(super) fn close_log_layer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.logs.picker.take().is_none() && self.logs.expanded.take().is_none() {
            if !self.logs.search.read(cx).text().is_empty() {
                self.logs.search.update(cx, |input, cx| input.clear(cx));
            } else {
                self.logs.close();
                reset_scroll("control-center-scroll");
            }
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(super) fn toggle_logs(&mut self, cx: &mut Context<Self>) {
        self.clear_confirmation(cx);
        if self.logs.open {
            self.logs.close();
        } else {
            self.logs.open = true;
            self.logs.loading = true;
            self.watch_logs(cx);
        }
        reset_scroll("control-center-scroll");
        cx.notify();
    }

    fn watch_logs(&mut self, cx: &mut Context<Self>) {
        self.logs.subscription = None;
        if !self.logs.open || self.logs.writing {
            return;
        }
        let client = self.client.clone();
        self.logs.subscription = Some(cx.spawn(async move |this, cx| {
            let mut previous = None;
            loop {
                let client = client.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let Some(mut report) = client.diagnostics().logs(previous).await? else {
                            return Ok(None);
                        };
                        let lines = std::mem::take(&mut report.rows)
                            .into_iter()
                            .map(Line::new)
                            .collect();
                        Ok::<_, crate::application_api::AppError>(Some((report, lines)))
                    })
                    .await;
                let poll = this
                    .update(cx, |view, cx| {
                        let logs = &mut view.logs;
                        logs.loading = false;
                        match result {
                            Ok(Some((report, lines))) => {
                                previous = Some(report.revision);
                                logs.replace(report, lines);
                            }
                            Ok(None) => return logs.open && !logs.paused,
                            Err(_) => {
                                previous = None;
                                logs.failed = true;
                            }
                        }
                        cx.notify();
                        logs.open && !logs.paused
                    })
                    .unwrap_or(false);
                if !poll {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
    }

    fn pause_logs(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.logs.paused = paused;
        if paused {
            self.logs.subscription = None;
        } else {
            self.logs.page = 0;
            self.watch_logs(cx);
        }
        cx.notify();
    }

    fn change_logs(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.logs.writing {
            return;
        }
        if matches!(action, Action::Clear) && !self.request_confirm("clear-logs", cx) {
            return;
        }
        self.logs.picker = None;
        self.logs.writing = true;
        self.logs.subscription = None;
        cx.notify();
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let api = client.diagnostics();
            let result = match action {
                Action::Save(settings) => api.set_logging(settings).await,
                Action::Clear => api.clear_logs().await,
            };
            let _ = this.update(cx, |view, cx| {
                view.logs.writing = false;
                let message = match (action, result) {
                    (Action::Save(_), Ok(())) => tr("日志设置已保存", "Log settings saved"),
                    (Action::Clear, Ok(())) => {
                        view.logs.lines.clear();
                        view.logs.expanded = None;
                        view.logs.page = 0;
                        tr("已清理本地日志", "Local logs cleared")
                    }
                    (_, Err(_)) => tr(
                        "操作失败，请检查数据目录权限和可用空间",
                        "Operation failed; check data directory permissions and free space",
                    ),
                };
                view.show_toast(message, cx);
                view.watch_logs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn export_logs(&mut self, cx: &mut Context<Self>) {
        if self.logs.exporting || self.logs.writing {
            return;
        }
        self.logs.exporting = true;
        self.clear_confirmation(cx);
        cx.notify();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                tr(
                    "选择脱敏诊断包的保存目录",
                    "Choose a folder to save the diagnostic bundle",
                )
                .into(),
            ),
        });
        let client = self.client.clone();
        let snapshot = self.snapshot(cx);
        cx.spawn(async move |this, cx| {
            let message = match picker.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    match client
                        .diagnostics()
                        .export_logs(&snapshot, paths[0].clone())
                        .await
                    {
                        Ok(path) => Some(match current_locale() {
                            Locale::ZhCn => format!("诊断包已保存至 {}", path.display()),
                            Locale::EnUs => format!("Diagnostic bundle saved to {}", path.display()),
                        }),
                        Err(_) => Some(
                            tr(
                                "导出失败，请检查目录权限和可用空间",
                                "Export failed; check folder permissions and free space",
                            )
                            .into(),
                        ),
                    }
                }
                Ok(Err(_)) => Some(tr("无法选择保存目录", "Unable to choose save folder").into()),
                _ => None,
            };
            let _ = this.update(cx, |view, cx| {
                view.logs.exporting = false;
                if let Some(message) = message {
                    view.show_toast(message, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}
