//! 小米云服务（笔记、待办、相册、查找设备）视图模块与共享辅助组件。

mod actions;
mod find;
mod gallery;
mod notes;
mod todos;

use chrono::{Datelike, Local, TimeZone, Timelike};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Svg, div, prelude::*, px, svg,
};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::InterconnectWorkspace;

pub(super) fn icon_svg(path: &'static str, size_px: f32, color: impl Into<gpui::Hsla>) -> Svg {
    svg()
        .path(path)
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(color.into())
}

pub(super) fn format_bytes(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_string();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 笔记列表项日期格式：
/// - 今天：`HH:mm`
/// - 昨天：`昨天 HH:mm`
/// - 今年：`M月D日`
/// - 跨年：`YYYY年M月D日`
pub(super) fn format_official_note_list_date(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "-".to_string();
    }
    let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
        return "-".to_string();
    };
    let now = Local::now();
    let hhmm = format!("{:02}:{:02}", dt.hour(), dt.minute());
    if dt.year() == now.year() && dt.ordinal() == now.ordinal() {
        hhmm
    } else if dt.year() == now.year() && dt.ordinal() + 1 == now.ordinal() {
        format!("昨天 {hhmm}")
    } else if dt.year() == now.year() {
        format!("{}月{}日", dt.month(), dt.day())
    } else {
        format!("{}年{}月{}日", dt.year(), dt.month(), dt.day())
    }
}

/// 笔记编辑区元信息副标题（修改时间与字数统计）。
pub(super) fn format_official_editor_meta(ts_ms: i64, char_count: usize) -> String {
    let ts = if ts_ms > 0 {
        ts_ms
    } else {
        Local::now().timestamp_millis()
    };
    let date_part = if let Some(dt) = Local.timestamp_millis_opt(ts).single() {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute()
        )
    } else {
        "-".to_string()
    };
    format!("{date_part}  ·  {char_count} 字")
}

pub(super) fn format_timestamp_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "刚刚".to_string();
    }
    if let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() {
        dt.format("%Y-%m-%d %H:%M").to_string()
    } else {
        "刚刚".to_string()
    }
}

pub(super) fn format_official_date_group(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "最近上传".to_string();
    }
    let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
        return "最近上传".to_string();
    };
    let now = Local::now();
    if dt.year() == now.year() && dt.ordinal() == now.ordinal() {
        "今天".to_string()
    } else if dt.year() == now.year() && dt.ordinal() + 1 == now.ordinal() {
        "昨天".to_string()
    } else if dt.year() == now.year() {
        format!("{}月{}日", dt.month(), dt.day())
    } else {
        format!("{}年{}月{}日", dt.year(), dt.month(), dt.day())
    }
}

pub(super) fn format_duration_sec(sec: i64) -> String {
    let s = sec.max(0);
    let mins = s / 60;
    let rem = s % 60;
    format!("{mins:02}:{rem:02}")
}

pub(super) fn remain_days_from_delete_time(delete_time_ms: i64) -> i64 {
    if delete_time_ms <= 0 {
        return 30;
    }
    let now = Local::now().timestamp_millis();
    let elapsed_days = ((now - delete_time_ms).max(0)) / (24 * 3600 * 1000);
    (30 - elapsed_days).clamp(1, 30)
}

pub(super) fn open_url_in_system_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

impl InterconnectWorkspace {
    /// 顶部分类/设备切换浮层中的通用单选行（带 SVG 勾选标记）。
    pub(crate) fn render_popover_menu_row(
        &self,
        id: impl Into<gpui::ElementId>,
        label: &str,
        active: bool,
        palette: ThemePalette,
        on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id.into())
            .w_full()
            .px_3()
            .py_2()
            .rounded(px(8.0))
            .bg(if active {
                palette.surface_subtle
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .hover(move |s| s.bg(palette.surface_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(on_click)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.5))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(palette.text_primary)
                    .child(label.to_string()),
            )
            .when(active, |row| {
                row.child(icon_svg("icons/check.svg", 13.0, palette.accent))
            })
    }

    /// 云服务同步异常内联横幅（支持立即重试或关闭提示）。
    pub(super) fn render_cloud_error_banner(
        &self,
        id_prefix: &'static str,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let err_msg = self.cloud_error.as_ref()?.clone();
        Some(
            div()
                .w_full()
                .px_3()
                .py_2()
                .rounded(px(10.0))
                .bg(palette.danger_bg)
                .border_1()
                .border_color(palette.danger.opacity(0.28))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(palette.danger)
                        .child(format!("同步异常：{err_msg}")),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            ui_button(
                                (id_prefix, 1usize),
                                if self.cloud_syncing { "同步中…" } else { "重试" },
                                ButtonVariant::Subtle,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_cloud_all(cx);
                            })),
                        )
                        .child(
                            ui_button(
                                (id_prefix, 2usize),
                                "关闭",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                palette,
                            )
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cloud_error = None;
                                cx.notify();
                            })),
                        ),
                )
                .into_any_element(),
        )
    }
}
