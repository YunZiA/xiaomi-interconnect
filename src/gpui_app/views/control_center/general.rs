//! `通用`分页：开机自启动、外观主题、桌面提醒与剪贴板历史保留策略。

use crate::gpui_app::components::tokens::{FONT_BODY_SM, FONT_MD, RADIUS_CARD_SM, RADIUS_CONTROL};
use gpui::{
    Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, prelude::*, px, svg,
};

use super::ControlCenterModal;
use crate::application_api::RETENTION_OPTIONS;
use crate::gpui_app::components::{
    SegmentedOption, SegmentedSize, ui_grouped_card, ui_popover_surface, ui_section_label,
    ui_segmented_control, ui_switch_row, render_compact_popover_menu_row,
};
use crate::gpui_app::theme::{ThemeMode, ThemePalette};

impl ControlCenterModal {
    /// 渲染`通用`设置页。
    pub(super) fn render_control_tab_general(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                ui_grouped_card(palette)
                    .child(ui_switch_row(
                        "ctrl-autostart-switch",
                        "开机自启动",
                        None,
                        self.snapshot(cx).autostart_enabled,
                        false,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).autostart_enabled;
                            this.update_setting(
                                |snapshot| snapshot.autostart_enabled = next,
                                move |client| async move { client.settings().set_autostart(next).await },
                                None, "设置自启失败", cx,
                            );
                        }),
                    ))
                    .child(self.render_theme_segmented_row(palette, cx)),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label("桌面提醒", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(ui_switch_row(
                                "ctrl-notify-switch",
                                "系统桌面通知",
                                None,
                                self.snapshot(cx).notifications_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).notifications_enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.notifications_enabled = next,
                                        move |client| async move { client.settings().set_notifications(next).await },
                                        None, "保存桌面通知设置失败", cx,
                                    );
                                }),
                            ))
                            .child(ui_switch_row(
                                "ctrl-flash-switch",
                                "状态栏图标闪烁",
                                None,
                                self.snapshot(cx).tray_flash_enabled,
                                true,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).tray_flash_enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.tray_flash_enabled = next,
                                        move |client| async move { client.settings().set_tray_flash(next).await },
                                        None, "保存图标闪烁设置失败", cx,
                                    );
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label("剪贴板历史", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(ui_switch_row(
                                "ctrl-persist-switch",
                                "保存剪贴板历史",
                                None,
                                self.snapshot(cx).history_persistence_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).history_persistence_enabled;
                                    if !next {
                                        this.ttl_dropdown_open = false;
                                    }
                                    this.update_setting(
                                        |snapshot| snapshot.history_persistence_enabled = next,
                                        move |client| async move { client.settings().set_history_persistence(next).await },
                                        None, "保存历史记录开关失败", cx,
                                    );
                                }),
                            ))
                            .child(self.render_ttl_dropdown_row(palette, cx)),
                    ),
            )
    }

    /// 内联三态分段控件（跟随系统 / 浅色 / 深色），一键切换并同步刷新全部窗口。
    fn render_theme_segmented_row(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let current = crate::gpui_app::theme::current_theme_mode();
        let options = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];

        div()
            .w_full()
            .py_2p5()
            .min_h(px(44.0))
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .text_size(px(FONT_MD))
                    .text_color(palette.text_primary)
                    .child("外观主题"),
            )
            .child(ui_segmented_control(
                SegmentedSize::Md,
                false,
                palette,
                options
                    .into_iter()
                    .enumerate()
                    .map(|(idx, mode)| SegmentedOption {
                        id: ("ctrl-theme-seg", idx).into(),
                        label: mode.label().into(),
                        selected: current == mode,
                        on_click: Box::new(cx.listener(move |_this, _, _, cx| {
                            crate::gpui_app::theme::set_current_theme_mode(mode);
                            cx.refresh_windows();
                            cx.notify();
                        })),
                    })
                    .collect(),
            ))
    }

    fn render_ttl_dropdown_row(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.snapshot(cx).history_persistence_enabled;
        let open = enabled && self.ttl_dropdown_open;
        let pill_bg = palette.subtle_btn_bg;
        let pill_hover = palette.subtle_btn_hover;
        let current_secs = self.snapshot(cx).history_ttl_seconds;
        let current_label = RETENTION_OPTIONS
            .iter()
            .find(|(s, _)| *s == current_secs)
            .map(|(_, l)| *l)
            .unwrap_or("12 小时");

        div()
            .w_full()
            .py_2p5()
            .min_h(px(44.0))
            .when(!enabled, |el| el.opacity(0.45))
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .text_size(px(FONT_MD))
                    .text_color(palette.text_primary)
                    .child("保留时长"),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("ctrl-ttl-select-btn")
                            .h(px(28.0))
                            .px_2p5()
                            .rounded(px(RADIUS_CONTROL))
                            .bg(pill_bg)
                            .when(enabled, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(pill_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.ttl_dropdown_open = !this.ttl_dropdown_open;
                                        cx.notify();
                                    }))
                            })
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_size(px(FONT_BODY_SM))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(palette.text_primary)
                                    .child(current_label),
                            )
                            .child(
                                svg()
                                    .path(if open {
                                        "icons/chevron_up.svg"
                                    } else {
                                        "icons/chevron_down.svg"
                                    })
                                    .size(px(13.0))
                                    .text_color(palette.text_secondary),
                            ),
                    )
                    .when(open, |el| {
                        el.child(deferred(
                            ui_popover_surface("ctrl-ttl-dropdown-menu", palette)
                                .absolute()
                                .top(px(32.0))
                                .right_0()
                                .w(px(124.0))
                                .p_1()
                                .rounded(px(RADIUS_CARD_SM))
                                .gap_0p5()
                                .children(RETENTION_OPTIONS.iter().enumerate().map(
                                    |(idx, (secs, label))| {
                                        let target_secs = *secs;
                                        render_compact_popover_menu_row(
                                            ("ttl-dropdown-opt", idx), label, current_secs == *secs, palette,
                                            cx.listener(move |this, _, _, cx| {
                                                this.ttl_dropdown_open = false;
                                                this.update_setting(
                                                    |snapshot| snapshot.history_ttl_seconds = target_secs,
                                                    move |client| async move { client.settings().set_history_ttl(target_secs).await },
                                                    None, "设置保留时长失败", cx,
                                                );
                                            }),
                                        )
                                    },
                                )),
                        ).with_priority(1))
                    }),
            )
    }
}
