//! 运行日志子视图内容区。筛选项在工具栏下展开，避免遮挡设置弹窗的焦点与退出按钮。
use super::super::WorkspacePage;
use super::{presentation::Line, Action, ControlCenterModal, LogLevel, LogRole, Picker};
use crate::gpui_app::{
    components::{
        reset_scroll,
        tokens::{FONT_BODY_COMPACT, FONT_CAPTION, RADIUS_MD},
        ui_button, ui_search_box, ButtonSize, ButtonVariant,
    },
    theme::ThemePalette,
};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{div, prelude::*, px, Context, Div, FontWeight};

const PAGE: usize = 25;
/// 日志模块内部规范筛选键（与 `LogRecord::business()` 一致，展示文案由 `business_label` 映射）。
const BUSINESSES: &[&str] = &[
    "全部",
    "设备",
    "蓝牙",
    "P2P",
    "SDK",
    "账号",
    "剪贴板",
    "互传",
    "投屏",
    "文件",
    "通知",
    "响铃",
    "热点",
    "云服务",
    "系统",
];

pub(super) fn business_label(key: &'static str) -> &'static str {
    match key {
        "全部" => tr("全部", "All"),
        "设备" => tr("设备", "Devices"),
        "蓝牙" => tr("蓝牙", "Bluetooth"),
        "账号" => tr("账号", "Account"),
        "剪贴板" => tr("剪贴板", "Clipboard"),
        "互传" => tr("互传", "MiShare"),
        "投屏" => tr("投屏", "Mirroring"),
        "文件" => tr("文件", "Files"),
        "通知" => tr("通知", "Notifications"),
        "响铃" => tr("响铃", "Ring"),
        "热点" => tr("热点", "Hotspot"),
        "云服务" => tr("云服务", "Cloud"),
        "更新" => tr("更新", "Updates"),
        "系统" => tr("系统", "System"),
        other => other,
    }
}
const ROLES: [Option<LogRole>; 5] = [
    None,
    Some(LogRole::App),
    Some(LogRole::Ui),
    Some(LogRole::Confirm),
    Some(LogRole::Mirror),
];
const COPIES: [u8; 7] = [1, 2, 3, 4, 5, 6, 7];

fn row() -> Div {
    div().w_full().flex().items_center().gap_1p5()
}

fn action(
    id: &'static str,
    label: impl Into<gpui::SharedString>,
    variant: ButtonVariant,
    p: ThemePalette,
) -> gpui::Stateful<Div> {
    ui_button(id, label, variant, ButtonSize::Sm, p).debug_selector(|| id.into())
}

impl ControlCenterModal {
    fn picker_button(
        &self,
        picker: Picker,
        id: &'static str,
        label: String,
        p: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let active = self.logs.picker == Some(picker);
        action(
            id,
            label,
            if active {
                ButtonVariant::AccentTint
            } else {
                ButtonVariant::Subtle
            },
            p,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.clear_confirmation(cx);
            this.logs.picker = (!active).then_some(picker);
            cx.notify();
        }))
    }

    fn options(&self, picker: Picker, p: ThemePalette, cx: &Context<Self>) -> Div {
        let logs = &self.logs;
        let all_label = tr("全部", "All");
        let options: Vec<(String, bool)> = match picker {
            Picker::Role => ROLES
                .iter()
                .map(|&role| {
                    (
                        role.map_or(all_label, LogRole::label).into(),
                        logs.role == role,
                    )
                })
                .collect(),
            Picker::Business => BUSINESSES
                .iter()
                .map(|&key| {
                    (
                        business_label(key).into(),
                        logs.business.unwrap_or(BUSINESSES[0]) == key,
                    )
                })
                .collect(),
            Picker::Severity | Picker::Logging => LogLevel::ALL
                .iter()
                .map(|&level| {
                    let (text, selected) = if picker == Picker::Severity {
                        (
                            if level == LogLevel::Auto {
                                all_label
                            } else {
                                level.label()
                            },
                            logs.severity,
                        )
                    } else {
                        (level.label(), logs.report.settings.level)
                    };
                    (text.into(), selected == level)
                })
                .collect(),
            Picker::Retention => COPIES
                .iter()
                .map(|&n| {
                    (
                        match current_locale() {
                            Locale::ZhCn => format!("{n} 份"),
                            Locale::EnUs => {
                                if n == 1 {
                                    "1 copy".into()
                                } else {
                                    format!("{n} copies")
                                }
                            }
                        },
                        n == logs.report.settings.backups,
                    )
                })
                .collect(),
        };
        let mut panel = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .rounded(px(RADIUS_MD))
            .p_2()
            .bg(p.surface_subtle)
            .text_size(px(FONT_CAPTION))
            .text_color(p.text_secondary);
        let note = match picker {
            Picker::Logging => Some(tr(
                "写入等级对所有进程生效。自动沿用 RUST_LOG，默认 INFO。",
                "Write level applies to all processes. Auto follows RUST_LOG (default: INFO).",
            )),
            Picker::Retention => Some(tr(
                "每个文件满 32 MiB 轮转。减少份数会删除较早的备份。",
                "Rotates at 32 MiB per file. Reducing copies deletes older backups.",
            )),
            _ => None,
        };
        if let Some(note) = note {
            panel = panel.child(note);
        }
        panel.child(
            row()
                .flex_wrap()
                .children(
                    options
                        .into_iter()
                        .enumerate()
                        .map(|(index, (label, selected))| {
                            ui_button(
                                ("log-option", index),
                                label,
                                if selected {
                                    ButtonVariant::AccentTint
                                } else {
                                    ButtonVariant::Ghost
                                },
                                ButtonSize::Sm,
                                p,
                            )
                            .debug_selector(move || format!("log-option-{index}").into())
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let mut settings = this.logs.report.settings;
                                    this.logs.picker = None;
                                    this.logs.expanded = None;
                                    this.logs.page = 0;
                                    match picker {
                                        Picker::Role => this.logs.role = ROLES[index],
                                        Picker::Business => {
                                            this.logs.business =
                                                (index != 0).then_some(BUSINESSES[index])
                                        }
                                        Picker::Severity => {
                                            this.logs.severity = LogLevel::ALL[index]
                                        }
                                        Picker::Logging => {
                                            settings.level = LogLevel::ALL[index];
                                            this.change_logs(Action::Save(settings), cx);
                                        }
                                        Picker::Retention => {
                                            settings.backups = COPIES[index];
                                            this.change_logs(Action::Save(settings), cx);
                                        }
                                    }
                                    cx.notify();
                                },
                            ))
                        }),
                ),
        )
    }

    pub(in super::super) fn render_logs(&self, p: ThemePalette, cx: &Context<Self>) -> Div {
        let logs = &self.logs;
        let lines = logs.matching(&logs.search.read(cx).text());
        let settings = logs.report.settings;
        let confirming = self.confirm.is_confirming("clear-logs");
        let severity = if logs.severity == LogLevel::Auto {
            tr("全部", "All")
        } else {
            logs.severity.label()
        };
        let count = lines.len();
        let pages = count.div_ceil(PAGE).max(1);
        let page = logs.page.min(pages - 1);
        let mut panel = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .text_color(p.text_secondary)
            .text_size(px(FONT_CAPTION))
            .child(
                row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui_search_box(&logs.search, p, cx)),
                    )
                    .child(
                        action(
                            "logs-pause",
                            if logs.paused {
                                tr("继续", "Resume")
                            } else {
                                tr("暂停", "Pause")
                            },
                            ButtonVariant::Subtle,
                            p,
                        )
                        .on_click(
                            cx.listener(|this, _, _, cx| this.pause_logs(!this.logs.paused, cx)),
                        ),
                    ),
            )
            .child(
                row()
                    .flex_wrap()
                    .child(self.picker_button(
                        Picker::Business,
                        "logs-business",
                        logs.business.map_or_else(
                            || tr("业务", "Module").to_owned(),
                            |b| match current_locale() {
                                Locale::ZhCn => format!("业务：{}", business_label(b)),
                                Locale::EnUs => format!("Module: {}", business_label(b)),
                            },
                        ),
                        p,
                        cx,
                    ))
                    .child(self.picker_button(
                        Picker::Role,
                        "logs-role",
                        logs.role.map_or_else(
                            || tr("进程", "Process").to_owned(),
                            |r| match current_locale() {
                                Locale::ZhCn => format!("进程：{}", r.label()),
                                Locale::EnUs => format!("Process: {}", r.label()),
                            },
                        ),
                        p,
                        cx,
                    ))
                    .child(self.picker_button(
                        Picker::Severity,
                        "logs-level",
                        if logs.severity == LogLevel::Auto {
                            tr("级别", "Level").to_owned()
                        } else {
                            match current_locale() {
                                Locale::ZhCn => format!("级别：{severity}"),
                                Locale::EnUs => format!("Level: {severity}"),
                            }
                        },
                        p,
                        cx,
                    )),
            )
            .child(
                row()
                    .flex_wrap()
                    .child(self.picker_button(
                        Picker::Logging,
                        "logs-writing",
                        match current_locale() {
                            Locale::ZhCn => format!("写入：{}", settings.level.label()),
                            Locale::EnUs => format!("Write: {}", settings.level.label()),
                        },
                        p,
                        cx,
                    ))
                    .child(self.picker_button(
                        Picker::Retention,
                        "logs-copies",
                        match current_locale() {
                            Locale::ZhCn => format!("备份：{} 份", settings.backups),
                            Locale::EnUs => format!("Backups: {}", settings.backups),
                        },
                        p,
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(
                        action(
                            "logs-clear",
                            if confirming {
                                tr("确认清空", "Confirm Clear")
                            } else {
                                tr("清理日志", "Clear Logs")
                            },
                            if confirming {
                                ButtonVariant::DangerTint
                            } else {
                                ButtonVariant::Subtle
                            },
                            p,
                        )
                        .on_click(
                            cx.listener(|this, _, _, cx| this.change_logs(Action::Clear, cx)),
                        ),
                    ),
            );
        if let Some(picker) = logs.picker {
            panel = panel.child(self.options(picker, p, cx));
        }
        if logs.report.config_invalid {
            panel = panel.child(div().text_color(p.danger).child(tr(
                "日志配置无效，请重新选择写入等级或备份份数。",
                "Invalid log configuration. Please re-select the write level or backup count.",
            )));
        }
        if confirming {
            panel = panel.child(div().text_color(p.danger).child(tr(
                "清空所有进程的当前日志、崩溃记录和轮转备份？",
                "Clear current logs, crash records, and rotated backups for all processes?",
            )));
        }
        let info = format!("{:.1} MiB", logs.report.bytes as f64 / 1048576.);
        panel = panel.child(
            row()
                .px_1()
                .child(
                    div()
                        .flex_1()
                        .text_color(if logs.failed { p.danger } else { p.text_muted })
                        .child(logs.stats(&lines)),
                )
                .child(info),
        );
        if logs.report.skipped > 0 || logs.report.truncated {
            let mut hint = String::new();
            if logs.report.truncated {
                hint.push_str(tr(
                    "仅显示近期记录，导出包含所有可校验的日志。",
                    "Showing recent entries only. Exports include all verified logs.",
                ));
            }
            if logs.report.skipped > 0 {
                if !hint.is_empty() && current_locale() == Locale::EnUs {
                    hint.push(' ');
                }
                hint.push_str(&match current_locale() {
                    Locale::ZhCn => format!("已跳过 {} 条旧版或无效记录。", logs.report.skipped),
                    Locale::EnUs => {
                        format!("Skipped {} legacy or invalid entries.", logs.report.skipped)
                    }
                });
            }
            panel = panel.child(div().text_color(p.text_muted).child(hint));
        }
        if count == 0 && !logs.loading && !logs.failed {
            panel = panel.child(div().py_5().text_center().child(if logs.lines.is_empty() {
                tr("暂无日志", "No logs yet")
            } else {
                tr("没有符合条件的日志", "No matching logs")
            }));
        } else {
            panel = panel.child(
                div().flex().flex_col().gap_1().children(
                    lines
                        .into_iter()
                        .skip(page * PAGE)
                        .take(PAGE)
                        .enumerate()
                        .map(|(i, line)| self.log_row(i, line, p, cx)),
                ),
            );
        }
        if pages > 1 {
            panel = panel.child(
                row()
                    .justify_center()
                    .when(page > 0, |bar| {
                        bar.child(
                            action("logs-prev", tr("上一页", "Previous"), ButtonVariant::Subtle, p)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.logs.page = page - 1;
                                    reset_scroll("control-center-scroll");
                                    cx.notify();
                                })),
                        )
                    })
                    .child(format!("{} / {pages}", page + 1))
                    .when(page + 1 < pages, |bar| {
                        bar.child(
                            action("logs-next", tr("下一页", "Next"), ButtonVariant::Subtle, p)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pause_logs(true, cx);
                                    this.logs.page = page + 1;
                                    reset_scroll("control-center-scroll");
                                })),
                        )
                    }),
            );
        }
        panel
    }

    fn log_row(
        &self,
        index: usize,
        line: &Line,
        p: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let color = match line.level {
            LogLevel::Error => p.danger,
            LogLevel::Warn => p.warning,
            LogLevel::Info => p.accent,
            _ => p.text_muted,
        };
        let full = line.full.clone();
        let expanded = self.logs.expanded.as_ref() == Some(&full);
        let trace_id = line.trace_id;
        let selection = full.clone();
        div()
            .id(("log-row", index))
            .rounded(px(RADIUS_MD))
            .w_full()
            .p_2()
            .debug_selector(move || format!("log-row-{index}").into())
            .bg(p.elevated_bg)
            .hover(move |style| style.bg(p.surface_hover))
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                row()
                    .child(
                        div()
                            .text_color(color)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(line.level.label()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(p.text_muted)
                            .child(line.detail.clone()),
                    )
                    .when_some(trace_id, |bar, id| {
                        bar.child(
                            div()
                                .id(("logs-trace", index))
                                .text_color(p.accent)
                                .child(tr("追踪", "Trace"))
                                .debug_selector(move || format!("logs-trace-{index}").into())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.logs.business = None;
                                    this.logs.role = None;
                                    this.logs.severity = LogLevel::Auto;
                                    this.logs.search.update(cx, |input, cx| {
                                        input.set_text(format!("{id:032x}"), cx)
                                    });
                                    reset_scroll("control-center-scroll");
                                })),
                        )
                    })
                    .child(
                        div()
                            .id(("logs-copy", index))
                            .text_color(p.accent)
                            .child(tr("复制", "Copy"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.services.copy_text_with_toast(
                                    full.clone(),
                                    tr("已复制日志详情", "Log details copied"),
                                    cx,
                                );
                            })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .text_color(p.text_primary)
                    .text_size(px(FONT_BODY_COMPACT))
                    .child(if expanded {
                        line.full.clone()
                    } else {
                        line.title.clone()
                    }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.logs.expanded = (!expanded).then(|| selection.clone());
                cx.notify();
            }))
    }
}
