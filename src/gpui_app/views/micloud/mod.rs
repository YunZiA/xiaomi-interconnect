//! 小米云服务（笔记、待办、相册、查找设备）视图模块与共享辅助组件。

mod editor;
mod find;
mod gallery;
mod notes;
mod todos;

pub(crate) use self::{
    find::CloudFindView, gallery::CloudGalleryView, notes::CloudNotesView, todos::CloudTodosView,
};

use crate::gpui_app::components::tokens::{
    FONT_BODY_SM, FONT_CAPTION, RADIUS_CARD_SM, RADIUS_DIALOG,
};
use chrono::{Datelike, Local, TimeZone, Timelike};
use gpui::{
    div, prelude::*, px, svg, AnyElement, Context, FocusHandle, FontWeight, Global,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Svg,
};

use crate::gpui_app::components::{
    ui_button, ui_icon_button, ui_input_frame, ui_modal_dialog, ui_popover_backdrop,
    ui_popover_surface, ButtonSize, ButtonVariant, FocusScopeExt, IconButtonExt, InputFrameStyle,
};
use crate::gpui_app::store::ViewServices;
use crate::gpui_app::theme::ThemePalette;

pub(super) use crate::application_api::format_bytes;

/// 将持久化的系统相册名称映射为当前语言的显示名称。
pub(super) fn display_album_name(raw: &str) -> &str {
    match raw {
        "相机" => tr!(cloud::camera),
        "截屏" => tr!(cloud::screenshots),
        "所有视频" => tr!(cloud::videos),
        "最近删除" => tr!(common::recently_deleted),
        "默认相册" => tr!(cloud::default_album),
        other => other,
    }
}

/// 将持久化的系统笔记文件夹名称映射为当前语言的显示名称。
pub(super) fn display_note_folder_name(raw: &str) -> &str {
    match raw {
        "全部笔记" => tr!(common::all_notes),
        "未分类" => tr!(common::uncategorized),
        "默认文件夹" => tr!(cloud::default_folder),
        "最近删除" => tr!(common::recently_deleted),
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
        tr!(cloud::yesterday, hhmm)
    } else if dt.year() == now.year() {
        dt.format(tr!(date::month_day)).to_string()
    } else {
        dt.format(tr!(date::full_date)).to_string()
    }
}

pub(super) fn format_timestamp_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return tr!(common::just_now).to_string();
    }
    if let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() {
        dt.format("%Y-%m-%d %H:%M").to_string()
    } else {
        tr!(common::just_now).to_string()
    }
}

pub(super) fn format_official_date_group(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return tr!(cloud::recently_uploaded).to_string();
    }
    let Some(dt) = Local.timestamp_millis_opt(ts_ms).single() else {
        return tr!(cloud::recently_uploaded).to_string();
    };
    let now = Local::now();
    if dt.year() == now.year() && dt.ordinal() == now.ordinal() {
        tr!(common::today).to_string()
    } else if dt.year() == now.year() && dt.ordinal() + 1 == now.ordinal() {
        tr!(common::yesterday).to_string()
    } else if dt.year() == now.year() {
        dt.format(tr!(date::month_day)).to_string()
    } else {
        dt.format(tr!(date::full_date)).to_string()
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

/// 云服务四页顶部的精简异常提示条；需可信设备授权时提供「立即验证」入口呼出独立居中弹窗。
pub(super) fn render_cloud_error_banner<T: 'static>(
    services: &ViewServices,
    id_prefix: &'static str,
    palette: ThemePalette,
    cx: &mut Context<T>,
) -> Option<AnyElement> {
    let notice = services.cloud_error(cx)?;
    let auth_store = services.cloud.clone();
    let retry_store = services.cloud.clone();
    let dismiss_store = services.cloud.clone();
    let is_auth_only = notice.needs_authorization && !notice.can_retry;
    Some(
        div()
            .w_full()
            .px_3()
            .py_2()
            .rounded(px(RADIUS_CARD_SM))
            .bg(if is_auth_only {
                palette.warning_bg
            } else {
                palette.danger_bg
            })
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .debug_selector(|| "cloud-sync-message".into())
                    .w_full()
                    .text_size(px(FONT_CAPTION))
                    .text_color(if is_auth_only {
                        palette.warning
                    } else {
                        palette.danger
                    })
                    .child(notice.message),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .items_center()
                    .gap_1p5()
                    .children(notice.needs_authorization.then(|| {
                        ui_button(
                            (id_prefix, 3usize),
                            tr!(cloud::verify),
                            ButtonVariant::Primary,
                            ButtonSize::Sm,
                            palette,
                        )
                        .debug_selector(|| "cloud-auth-open".into())
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            auth_store.update(cx, |store, cx| store.open_auth_modal(cx))
                        })
                    }))
                    .children(notice.can_retry.then(|| {
                        ui_button(
                            (id_prefix, 1usize),
                            if services.cloud_syncing(cx) {
                                tr!(common::syncing)
                            } else {
                                tr!(common::retry)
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
                            tr!(common::dismiss),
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

/// 跨帧复用云安全验证弹窗的模态焦点陷阱句柄，避免与窗口根节点共享同一 `FocusHandle`。
struct CloudAuthTrapFocus(FocusHandle);
impl Global for CloudAuthTrapFocus {}

/// 工作台层级的云服务可信设备安全验证独立居中弹窗（覆盖侧栏，统一承接 6 位验证码发送与校验）。
pub(crate) fn render_cloud_auth_modal(
    services: &ViewServices,
    palette: ThemePalette,
    cx: &mut Context<crate::gpui_app::workspace::InterconnectWorkspace>,
) -> Option<Stateful<gpui::Div>> {
    let store = services.cloud.read(cx);
    if !store.is_auth_modal_open() {
        return None;
    }
    let notice = services.cloud_error(cx)?;
    let busy = store.verifying();
    let input = store.verification_input();
    let hint = store
        .auth_hint()
        .map(|(text, is_error)| (text.to_owned(), is_error));
    let sent = input.is_some();

    let trap_focus = if let Some(existing) = cx.try_global::<CloudAuthTrapFocus>() {
        existing.0.clone()
    } else {
        let handle = cx.focus_handle();
        cx.set_global(CloudAuthTrapFocus(handle.clone()));
        handle
    };

    let close_store = services.cloud.clone();
    let backdrop_store = services.cloud.clone();
    let later_store = services.cloud.clone();
    let send_store = services.cloud.clone();
    let verify_store = services.cloud.clone();

    let header = div()
        .w_full()
        .flex_shrink_0()
        .pl_5()
        .pr_4()
        .pt_4()
        .pb_2()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .debug_selector(|| "cloud-auth-title".into())
                .text_size(px(17.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_primary)
                .child(tr!(cloud::trusted_device_verification)),
        )
        .child(
            ui_icon_button(
                "cloud-auth-close",
                "icons/close.svg",
                palette.text_secondary,
                palette,
            )
            .debug_selector(|| "cloud-auth-close".into())
            .with_hint(tr!(cloud::close_verification_dialog), palette)
            .rounded_full()
            .on_click(move |_, _, cx| {
                close_store.update(cx, |s, cx| s.close_auth_modal(cx));
            }),
        );

    let body = div()
        .w_full()
        .px_5()
        .py_2()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .w_full()
                .text_size(px(FONT_BODY_SM))
                .line_height(px(19.0))
                .text_color(palette.text_secondary)
                .child(notice.message),
        )
        .when_some(hint, |col, (text, is_error)| {
            col.child(
                div()
                    .debug_selector(|| "cloud-auth-hint".into())
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded(px(RADIUS_CARD_SM))
                    .bg(if is_error {
                        palette.danger_bg
                    } else {
                        palette.accent_bg
                    })
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(18.0))
                    .text_color(if is_error {
                        palette.danger
                    } else {
                        palette.accent
                    })
                    .child(text),
            )
        })
        .when_some(input, |col, code_input| {
            col.child(
                div()
                    .debug_selector(|| "cloud-auth-input".into())
                    .w_full()
                    .child(ui_input_frame(InputFrameStyle::Editor, palette).child(code_input)),
            )
        });

    let footer = div()
        .w_full()
        .flex_shrink_0()
        .px_5()
        .pt_3()
        .pb_4()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .when(!sent, |row| {
            row.child(
                ui_button(
                    "cloud-auth-later",
                    tr!(cloud::later),
                    ButtonVariant::Subtle,
                    ButtonSize::Lg,
                    palette,
                )
                .on_click(move |_, _, cx| {
                    later_store.update(cx, |s, cx| s.close_auth_modal(cx));
                }),
            )
            .child(
                ui_button(
                    "cloud-auth-send",
                    if busy {
                        tr!(cloud::sending)
                    } else {
                        tr!(cloud::send_code)
                    },
                    ButtonVariant::Primary,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "cloud-auth-send".into())
                .when(busy, |btn| btn.opacity(0.55))
                .when(!busy, |btn| {
                    let send_store = send_store.clone();
                    btn.on_click(move |_, _, cx| {
                        send_store.update(cx, |s, cx| s.authorize(false, cx));
                    })
                }),
            )
        })
        .when(sent, |row| {
            row.child(
                ui_button(
                    "cloud-auth-send",
                    if busy {
                        tr!(cloud::working)
                    } else {
                        tr!(cloud::resend_code)
                    },
                    ButtonVariant::Subtle,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "cloud-auth-send".into())
                .when(busy, |btn| btn.opacity(0.55))
                .when(!busy, |btn| {
                    btn.on_click(move |_, _, cx| {
                        send_store.update(cx, |s, cx| s.authorize(false, cx));
                    })
                }),
            )
            .child(
                ui_button(
                    "cloud-auth-verify",
                    if busy {
                        tr!(cloud::verifying)
                    } else {
                        tr!(cloud::verify_sync)
                    },
                    ButtonVariant::Primary,
                    ButtonSize::Lg,
                    palette,
                )
                .debug_selector(|| "cloud-auth-verify".into())
                .when(busy, |btn| btn.opacity(0.55))
                .when(!busy, |btn| {
                    btn.on_click(move |_, _, cx| {
                        verify_store.update(cx, |s, cx| s.authorize(true, cx));
                    })
                }),
            )
        });

    let dialog = ui_popover_surface("cloud-auth-dialog-surface", palette)
        .debug_selector(|| "cloud-auth-dialog".into())
        .w(px(420.0))
        .max_w_full()
        .rounded(px(RADIUS_DIALOG))
        .border_1()
        .border_color(palette.border)
        .child(header)
        .child(body)
        .child(footer);

    Some(
        ui_popover_backdrop("cloud-auth-backdrop", move |_, cx| {
            backdrop_store.update(cx, |s, cx| s.close_auth_modal(cx));
        })
        .debug_selector(|| "cloud-auth-backdrop".into())
        .bg(palette.scrim_light)
        .px_4()
        .py_6()
        .flex()
        .items_center()
        .justify_center()
        .focus_trap_scope(40, &trap_focus, cx)
        .child(ui_modal_dialog(
            "cloud-auth-dialog",
            tr!(cloud::trusted_device_verification),
            dialog,
        )),
    )
}
