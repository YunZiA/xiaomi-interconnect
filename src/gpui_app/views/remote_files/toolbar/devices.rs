//! 设备名常驻顶栏。悬停提示和下拉列表共用已有的容量快照，查看容量不会发起远程查询。

use super::{
    PageLayout, RemoteDeviceFileState, RemoteFilesView, ThemePalette, ToolbarMenu, WorkspacePage,
};
use crate::application_api::format_bytes;
use crate::gpui_app::components::{
    ui_fraction_bar, ToolHint, FONT_BODY_COMPACT, FONT_CAPTION, FONT_MD, PAGE_CONTROL_HEIGHT_PX,
    RADIUS_MD,
};
use crate::i18n::{current_locale, tr, Locale};
use gpui::{
    div, prelude::*, px, svg, Context, Div, FontWeight, MouseButton, Role, SharedString, Stateful,
};

/// 沿用首个存储卷的读数。缺少容量或总量为零时不显示用量，避免把未知状态当成空盘。
fn storage_usage(state: &RemoteDeviceFileState) -> Option<(SharedString, f32)> {
    let info = state
        .storage_info
        .first()
        .filter(|info| info.total_size > 0)?;
    let used = info.total_size.saturating_sub(info.available_size);
    let label = match current_locale() {
        Locale::ZhCn => format!(
            "已用 {} / {}",
            format_bytes(used),
            format_bytes(info.total_size)
        ),
        Locale::EnUs => format!(
            "Used {} / {}",
            format_bytes(used),
            format_bytes(info.total_size)
        ),
    };
    Some((label.into(), used as f32 / info.total_size as f32))
}

impl RemoteFilesView {
    pub(super) fn device_button(
        &self,
        name: String,
        state: Option<&RemoteDeviceFileState>,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let open = self.toolbar_menu == Some(ToolbarMenu::Devices);
        let tint = if open {
            palette.accent
        } else {
            palette.text_secondary
        };
        div()
            .id("rf-device-scope-btn")
            .debug_selector(|| "rf-device-scope-btn".into())
            .group("rf-device-scope")
            .role(Role::Button)
            .aria_label(name.clone())
            .aria_expanded(open)
            .h(px(PAGE_CONTROL_HEIGHT_PX))
            .min_w_0()
            .px_1()
            .flex()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(
                cx.listener(|this, _, _, cx| this.open_toolbar_menu(ToolbarMenu::Devices, cx)),
            )
            .when_some(state.and_then(storage_usage), |button, (label, _)| {
                button
                    .aria_description(label.clone())
                    .tooltip(move |_, cx| cx.new(|_| ToolHint(label.clone(), palette)).into())
            })
            .child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .mr_3()
                    .flex_shrink_0()
                    .bg(palette.text_muted.opacity(0.28)),
            )
            .child(
                div()
                    .debug_selector(|| "rf-device-name".into())
                    .min_w_0()
                    .max_w(px(180.0))
                    .truncate()
                    .text_size(px(FONT_BODY_COMPACT))
                    .text_color(tint)
                    .group_hover("rf-device-scope", move |s| s.text_color(palette.accent))
                    .child(name),
            )
            .child(
                svg()
                    .debug_selector(|| "rf-device-chevron".into())
                    .path(if open {
                        "icons/chevron_up.svg"
                    } else {
                        "icons/chevron_down.svg"
                    })
                    .ml_1()
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(tint)
                    .group_hover("rf-device-scope", move |s| s.text_color(palette.accent)),
            )
    }

    pub(super) fn device_menu(
        &self,
        devices: Vec<(String, String)>,
        selected: &str,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let panel = PageLayout::menu("rf-device-scope-popover", palette)
            .w(px(248.0))
            .p_1p5()
            .border_1()
            .border_color(palette.selection_overlay);
        if devices.is_empty() {
            return panel.child(
                div()
                    .px_3()
                    .py_1p5()
                    .text_size(px(FONT_CAPTION))
                    .text_color(palette.text_muted)
                    .child(tr(
                        "暂无支持远程文件的设备",
                        "No devices support remote files",
                    )),
            );
        }
        let options = devices.into_iter().enumerate().map(|(idx, (id, name))| {
            let active = id.eq_ignore_ascii_case(selected);
            let usage = self
                .remote_file_states
                .iter()
                .find(|state| state.device_id.eq_ignore_ascii_case(&id))
                .and_then(storage_usage);
            let title = div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .debug_selector(|| format!("rf-device-option-name-{idx}"))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(FONT_MD))
                        .font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(palette.text_primary)
                        .child(name.clone()),
                )
                .when(active, |row| {
                    row.child(
                        svg()
                            .path("icons/check.svg")
                            .size(px(13.0))
                            .flex_shrink_0()
                            .text_color(palette.accent),
                    )
                });
            div()
                .id(("rf-dev-pop-item", idx))
                .debug_selector(|| format!("rf-device-option-{idx}"))
                .role(Role::ListBoxOption)
                .aria_label(name)
                .aria_selected(active)
                .flex_shrink_0()
                .w_full()
                .px_2p5()
                .py_2()
                .rounded(px(RADIUS_MD))
                .when(active, |row| row.bg(palette.surface_subtle))
                .hover(move |s| s.bg(palette.surface_hover))
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap_1()
                .child(title)
                .when_some(usage, |row, (label, fraction)| {
                    row.aria_description(label.clone())
                        .child(
                            div()
                                .debug_selector(|| format!("rf-storage-summary-{idx}"))
                                .truncate()
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.text_secondary)
                                .child(label),
                        )
                        .child(ui_fraction_bar(fraction, palette))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.close_popovers(cx);
                    if !this
                        .remote_file_device_id
                        .as_ref()
                        .is_some_and(|current| current.eq_ignore_ascii_case(&id))
                    {
                        this.select_remote_file_device(id.clone(), cx);
                    }
                }))
        });
        panel.role(Role::ListBox).children(options)
    }
}
