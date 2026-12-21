//! 小米云服务（笔记、待办、相册、查找设备）视图模块与共享辅助组件。

mod find;
mod gallery;
mod notes;
mod todos;

pub(crate) use self::{
    find::CloudFindView, gallery::CloudGalleryView, notes::CloudNotesView, todos::CloudTodosView,
};

use crate::gpui_app::components::tokens::{FONT_CAPTION, RADIUS_CARD_SM};
use chrono::{Datelike, Local, TimeZone, Timelike};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Svg, div, px, svg,
};

use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button};
use crate::gpui_app::store::ViewServices;
use crate::gpui_app::theme::ThemePalette;

pub(super) use crate::gpui_app::backend::format_bytes;

pub(super) fn icon_svg(path: &'static str, size_px: f32, color: impl Into<gpui::Hsla>) -> Svg {
    svg()
        .path(path)
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(color.into())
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

/// 云服务同步异常内联横幅（支持立即重试或关闭提示）。
pub(super) fn render_cloud_error_banner<T: 'static>(
    services: &ViewServices,
    id_prefix: &'static str,
    palette: ThemePalette,
    cx: &mut Context<T>,
) -> Option<AnyElement> {
    let err_msg = services.cloud_error(cx)?;
    let retry_store = services.cloud.clone();
    let dismiss_store = services.cloud.clone();
    Some(
        div()
            .w_full()
            .px_3()
            .py_2()
            .rounded(px(RADIUS_CARD_SM))
            .bg(palette.danger_bg)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(FONT_CAPTION))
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
                            if services.cloud_syncing(cx) {
                                "同步中…"
                            } else {
                                "重试"
                            },
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            retry_store.update(cx, |store, cx| store.sync_all(cx))
                        }),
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
                        .on_click(move |_, _, cx| {
                            dismiss_store.update(cx, |store, cx| store.dismiss_error(cx))
                        }),
                    ),
            )
            .into_any_element(),
    )
}
