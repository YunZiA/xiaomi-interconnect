//! 小米云服务（笔记、待办、相册、查找设备）视图模块与共享辅助组件。

mod editor;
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
    div, px, svg, AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Svg,
};

use crate::gpui_app::components::{ui_button, ButtonSize, ButtonVariant};
use crate::gpui_app::store::ViewServices;
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::{current_locale, tr, Locale};

pub(super) use crate::application_api::format_bytes;

/// 将持久化的系统相册名称映射为当前语言的显示名称。
pub(super) fn display_album_name(raw: &str) -> &str {
    match raw {
        "相机" => tr("相机", "Camera"),
        "截屏" => tr("截屏", "Screenshots"),
        "所有视频" => tr("所有视频", "Videos"),
        "最近删除" => tr("最近删除", "Recently Deleted"),
        "默认相册" => tr("默认相册", "Default Album"),
        other => other,
    }
}

/// 将持久化的系统笔记文件夹名称映射为当前语言的显示名称。
pub(super) fn display_note_folder_name(raw: &str) -> &str {
    match raw {
        "全部笔记" => tr("全部笔记", "All Notes"),
        "未分类" => tr("未分类", "Uncategorized"),
        "默认文件夹" => tr("默认文件夹", "Default Folder"),
        "最近删除" => tr("最近删除", "Recently Deleted"),
        other => other,
    }
}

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
        match current_locale() {
            Locale::ZhCn => format!("昨天 {hhmm}"),
            Locale::EnUs => format!("Yesterday {hhmm}"),
        }
    } else if dt.year() == now.year() {
        match current_locale() {
            Locale::ZhCn => format!("{}月{}日", dt.month(), dt.day()),
            Locale::EnUs => dt.format("%b %-d").to_string(),
        }
    } else {
        match current_locale() {
            Locale::ZhCn => format!("{}年{}月{}日", dt.year(), dt.month(), dt.day()),
            Locale::EnUs => dt.format("%b %-d, %Y").to_string(),
        }
    }
}

pub(super) fn format_timestamp_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return tr("刚刚", "Just now").to_string();
    }
    if let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() {
        dt.format("%Y-%m-%d %H:%M").to_string()
    } else {
        tr("刚刚", "Just now").to_string()
    }
}

pub(super) fn format_official_date_group(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return tr("最近上传", "Recently Uploaded").to_string();
    }
    let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
        return tr("最近上传", "Recently Uploaded").to_string();
    };
    let now = Local::now();
    if dt.year() == now.year() && dt.ordinal() == now.ordinal() {
        tr("今天", "Today").to_string()
    } else if dt.year() == now.year() && dt.ordinal() + 1 == now.ordinal() {
        tr("昨天", "Yesterday").to_string()
    } else if dt.year() == now.year() {
        match current_locale() {
            Locale::ZhCn => format!("{}月{}日", dt.month(), dt.day()),
            Locale::EnUs => dt.format("%b %-d").to_string(),
        }
    } else {
        match current_locale() {
            Locale::ZhCn => format!("{}年{}月{}日", dt.year(), dt.month(), dt.day()),
            Locale::EnUs => dt.format("%b %-d, %Y").to_string(),
        }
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

/// 验证入口共用账号会话，不改变当前笔记、待办或相册的导航栈。
pub(super) fn render_cloud_error_banner<T: 'static>(
    services: &ViewServices,
    id_prefix: &'static str,
    palette: ThemePalette,
    cx: &mut Context<T>,
) -> Option<AnyElement> {
    let notice = services.cloud_error(cx)?;
    let authorization = notice.needs_authorization.then(|| {
        use crate::gpui_app::components::{ui_input_frame, FocusScopeExt, InputFrameStyle};
        let send = services.cloud.clone();
        let verify = send.clone();
        let busy = send.read(cx).verifying();
        let input = send.read(cx).verification_input();
        let sent = input.is_some();
        div()
            .id((id_prefix, 3usize))
            .focus_scope(30, cx)
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .children(
                input.map(|input| ui_input_frame(InputFrameStyle::Editor, palette).child(input)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        ui_button(
                            (id_prefix, 4usize),
                            if busy {
                                tr("处理中…", "Working…")
                            } else if sent {
                                tr("重新发送", "Resend")
                            } else {
                                tr("发送验证码", "Send code")
                            },
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "cloud-auth-send".into())
                        .on_click(move |_, _, cx| send.update(cx, |s, cx| s.authorize(false, cx))),
                    )
                    .children(sent.then(|| {
                        ui_button(
                            (id_prefix, 5usize),
                            tr("验证并同步", "Verify"),
                            ButtonVariant::Primary,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "cloud-auth-verify".into())
                        .on_click(move |_, _, cx| verify.update(cx, |s, cx| s.authorize(true, cx)))
                    })),
            )
    });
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
            .flex_col()
            .gap_1()
            .child(
                div()
                    .debug_selector(|| "cloud-sync-message".into())
                    .w_full()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.danger)
                    .child(notice.message),
            )
            .children(authorization)
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .items_center()
                    .gap_1p5()
                    .children(notice.can_retry.then(|| {
                        ui_button(
                            (id_prefix, 1usize),
                            if services.cloud_syncing(cx) {
                                tr("同步中…", "Syncing…")
                            } else {
                                tr("重试", "Retry")
                            },
                            ButtonVariant::Subtle,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "cloud-sync-retry".into())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            retry_store.update(cx, |store, cx| store.sync_all(cx))
                        })
                    }))
                    .child(
                        ui_button(
                            (id_prefix, 2usize),
                            tr("关闭", "Dismiss"),
                            ButtonVariant::Ghost,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "cloud-sync-dismiss".into())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            dismiss_store.update(cx, |store, cx| store.dismiss_error(cx))
                        }),
                    ),
            )
            .into_any_element(),
    )
}
