//! `通用`分页：开机自启动、外观主题、桌面提醒与剪贴板历史保留策略。

use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, RADIUS_CARD_SM};
use gpui::{
    deferred, div, prelude::*, px, svg, Context, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement, Styled,
};

use super::{layout::card, ControlCenterModal};
use crate::application_api::{
    retention_label, LanguagePreference, NotificationCategory, RETENTION_SECONDS,
};
use crate::gpui_app::components::{
    render_compact_popover_menu_row, ui_popover_surface, ui_section_label, ui_segmented_control,
    ui_switch_control_row, ui_switch_row, SegmentedOption, SegmentedSize,
};
use crate::gpui_app::theme::{self, ThemeMode, ThemePalette};

impl ControlCenterModal {
    pub(super) fn render_control_tab_general(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let notifications = self.snapshot(cx).notification_preferences;
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                card(palette)
                    .child(self.language_row(palette, cx))
                    .child(Self::theme_row(palette, cx))
                    .child(ui_switch_row(
                        "ctrl-autostart-switch",
                        tr!(general::launch_at_login),
                        None,
                        self.snapshot(cx).autostart_enabled,
                        true,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).autostart_enabled;
                            this.update_setting(
                                |snapshot| snapshot.autostart_enabled = next,
                                move |client| async move {
                                    client.settings().set_autostart(next).await
                                },
                                None,
                                tr!(general::failed_to_update_launch_at_login),
                                cx,
                            );
                        }),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(ui_section_label(
                        tr!(general::desktop_alerts),
                        palette,
                    ))
                    .child(
                        card(palette)
                            .child(ui_switch_row(
                                "ctrl-notify-switch",
                                tr!(general::desktop_notifications),
                                None,
                                notifications.enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).notification_preferences.enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.notification_preferences.enabled = next,
                                        move |client| async move {
                                            client.settings().set_notifications(next).await
                                        },
                                        None,
                                        tr!(general::failed_to_save_notification_setting),
                                        cx,
                                    );
                                }),
                            ))
                            .when(notifications.enabled, |card| {
                                card.children(NotificationCategory::ALL.map(|category| {
                                    self.notification_category_switch(
                                        category,
                                        notifications.is_enabled(category),
                                        palette,
                                        cx,
                                    )
                                }))
                            })
                            .child(ui_switch_row(
                                "ctrl-flash-switch",
                                tr!(general::flash_tray_icon),
                                None,
                                self.snapshot(cx).tray_flash_enabled,
                                true,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot(cx).tray_flash_enabled;
                                    this.update_setting(
                                        |snapshot| snapshot.tray_flash_enabled = next,
                                        move |client| async move {
                                            client.settings().set_tray_flash(next).await
                                        },
                                        None,
                                        tr!(general::failed_to_save_tray_flash_setting),
                                        cx,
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
                    .child(ui_section_label(
                        tr!(general::clipboard_history),
                        palette,
                    ))
                    .child(
                        card(palette)
                            .child(
                                ui_switch_control_row(
                                    "ctrl-persist-switch",
                                    tr!(general::save_clipboard_history),
                                    Some(tr!(general::clear_clipboard_warning)),
                                    self.snapshot(cx).history_persistence_enabled,
                                    true,
                                    false,
                                    palette,
                                    cx.listener(|this, _, window, cx| {
                                        if this.snapshot(cx).history_persistence_enabled {
                                            this.ttl_dropdown_open = false;
                                            this.wifi_self_test.open = false;
                                            this.join_code.hide();
                                            this.disable_history_confirm_open = true;
                                            window.focus(&this.disable_history_cancel_focus, cx);
                                            cx.notify();
                                            return;
                                        }
                                        this.update_setting(
                                            |snapshot| snapshot.history_persistence_enabled = true,
                                            move |client| async move {
                                                client
                                                    .settings()
                                                    .set_history_persistence(true)
                                                    .await
                                            },
                                            None,
                                            tr!(common::failed_to_save_history_setting),
                                            cx,
                                        );
                                    }),
                                )
                                .debug_selector(|| "ctrl-persist-row".into()),
                            )
                            .child(self.render_ttl_dropdown_row(palette, cx)),
                    ),
            )
            .when(self.shows_windows_shell_menu_section(), |col| {
                col.child(self.render_windows_shell_menu_section(palette, cx))
            })
    }

    fn render_windows_shell_menu_section(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(ui_section_label(
                tr!(general::explorer_menu),
                palette,
            ))
            .child(
                card(palette)
                    .child(ui_switch_row(
                        "ctrl-win-context-menu-switch",
                        tr!(general::file_context_menu),
                        Some(tr!(general::context_menu_hint)),
                        self.snapshot(cx).windows_context_menu_enabled,
                        false,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).windows_context_menu_enabled;
                            this.update_setting(
                                |snapshot| snapshot.windows_context_menu_enabled = next,
                                move |client| async move {
                                    client.settings().set_windows_context_menu(next).await
                                },
                                None,
                                tr!(general::failed_to_update_file_context_menu),
                                cx,
                            );
                        }),
                    ))
                    .child(ui_switch_row(
                        "ctrl-win-sendto-switch",
                        tr!(general::send_to_menu),
                        Some(tr!(general::send_to_hint)),
                        self.snapshot(cx).windows_sendto_enabled,
                        true,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot(cx).windows_sendto_enabled;
                            this.update_setting(
                                |snapshot| snapshot.windows_sendto_enabled = next,
                                move |client| async move {
                                    client.settings().set_windows_sendto(next).await
                                },
                                None,
                                tr!(general::failed_to_update_send_to_menu),
                                cx,
                            );
                        }),
                    )),
            )
    }

    fn notification_category_switch(
        &self,
        category: NotificationCategory,
        enabled: bool,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (id, title, failure) = match category {
            NotificationCategory::Clipboard => (
                "ctrl-clipboard-notification-switch",
                tr!(common::clipboard),
                tr!(general::clipboard_notification_failed),
            ),
            NotificationCategory::MiShare => (
                "ctrl-mishare-notification-switch",
                tr!(common::mishare),
                tr!(general::mishare_notification_failed),
            ),
            NotificationCategory::PhoneNotification => (
                "ctrl-phone-notification-switch",
                tr!(common::notifications),
                tr!(general::relay_notification_failed),
            ),
            NotificationCategory::RingFind => (
                "ctrl-ringfind-notification-switch",
                tr!(general::find_device),
                tr!(general::find_notification_failed),
            ),
        };
        ui_switch_row(
            id,
            title,
            None,
            enabled,
            false,
            palette,
            cx.listener(move |this, _, _, cx| {
                let next = !this
                    .snapshot(cx)
                    .notification_preferences
                    .is_enabled(category);
                this.update_setting(
                    |snapshot| snapshot.notification_preferences.set(category, next),
                    move |client| async move {
                        client
                            .settings()
                            .set_notification_category(category, next)
                            .await
                    },
                    None,
                    failure,
                    cx,
                );
            }),
        )
    }

    fn language_row(&self, palette: ThemePalette, cx: &Context<Self>) -> gpui::Div {
        let current = self.snapshot(cx).language;
        let options = LanguagePreference::ALL
            .into_iter()
            .enumerate()
            .map(|(idx, pref)| SegmentedOption {
                id: ("ctrl-lang-seg", idx).into(),
                label: pref.option_label().into(),
                selected: current == pref,
                on_click: Box::new(cx.listener(move |this, _, window, cx| {
                    if this.snapshot(cx).language == pref {
                        return;
                    }
                    crate::i18n::set_language_preference(pref);
                    window.set_window_title(crate::gpui_app::workspace_window_title());
                    #[cfg(target_os = "macos")]
                    crate::gpui_app::refresh_macos_app_menus(cx);
                    cx.refresh_windows();
                    this.update_setting(
                        |snapshot| snapshot.language = pref,
                        move |client| async move { client.settings().set_language(pref).await },
                        None,
                        tr!(general::failed_to_save_language_setting),
                        cx,
                    );
                })),
            })
            .collect();
        div()
            .w_full()
            .h(px(44.))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(palette.surface_hover)
            .child(
                div()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(tr!(general::language)),
            )
            .child(
                ui_segmented_control(SegmentedSize::Md, false, palette, options)
                    .debug_selector(|| "settings-language".into())
                    .bg(palette.subtle_btn_hover),
            )
    }

    fn theme_row(palette: ThemePalette, cx: &Context<Self>) -> gpui::Div {
        let current = theme::current_theme_mode();
        let options = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark]
            .into_iter()
            .enumerate()
            .map(|(idx, mode)| SegmentedOption {
                id: ("ctrl-theme-seg", idx).into(),
                label: mode.label().into(),
                selected: current == mode,
                on_click: Box::new(cx.listener(move |_, _, _, cx| {
                    if theme::current_theme_mode() != mode {
                        theme::set_current_theme_mode(mode);
                        cx.refresh_windows();
                        cx.notify();
                    }
                })),
            })
            .collect();
        div()
            .w_full()
            .h(px(44.))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(palette.surface_hover)
            .child(
                div()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(tr!(general::appearance)),
            )
            .child(
                ui_segmented_control(SegmentedSize::Md, false, palette, options)
                    .debug_selector(|| "settings-theme".into())
                    .bg(palette.subtle_btn_hover),
            )
    }

    fn render_ttl_dropdown_row(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.snapshot(cx).history_persistence_enabled;
        let open = enabled && self.ttl_dropdown_open;
        let current_secs = self.snapshot(cx).history_ttl_seconds;
        let current_label = retention_label(current_secs);

        div()
            .w_full()
            .h(px(44.0))
            .when(!enabled, |el| el.opacity(0.45))
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .text_size(px(FONT_BODY_LG))
                    .text_color(palette.text_primary)
                    .child(tr!(general::retention)),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("ctrl-ttl-select-btn")
                            .debug_selector(|| "settings-retention".into())
                            .h(px(30.0))
                            .px_2()
                            .rounded(px(crate::gpui_app::components::RADIUS_CONTROL))
                            .when(open, |el| el.bg(palette.surface_hover))
                            .when(enabled, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(palette.surface_hover))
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
                                    .text_color(palette.text_secondary)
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
                        el.child(
                            deferred(
                                ui_popover_surface("ctrl-ttl-dropdown-menu", palette)
                                    .debug_selector(|| "settings-retention-menu".into())
                                    .absolute()
                                    // 保留时长位于最后一行，向上展开以避开窗口底边。
                                    .bottom(px(36.0))
                                    .right_0()
                                    .w(px(138.0))
                                    .p_1()
                                    .rounded(px(RADIUS_CARD_SM))
                                    .gap_0p5()
                                    .children(RETENTION_SECONDS.iter().enumerate().map(
                                        |(idx, secs)| {
                                            let target_secs = *secs;
                                            let label = retention_label(target_secs);
                                            render_compact_popover_menu_row(
                                                ("ttl-dropdown-opt", idx),
                                                label,
                                                current_secs == target_secs,
                                                palette,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.ttl_dropdown_open = false;
                                                    this.update_setting(
                                                        |snapshot| {
                                                            snapshot.history_ttl_seconds =
                                                                target_secs
                                                        },
                                                        move |client| async move {
                                                            client
                                                                .settings()
                                                                .set_history_ttl(target_secs)
                                                                .await
                                                        },
                                                        None,
                                                        tr!(general::failed_to_update_retention),
                                                        cx,
                                                    );
                                                }),
                                            )
                                        },
                                    )),
                            )
                            .with_priority(1),
                        )
                    }),
            )
    }
}
