//! `通用`分页：开机自启动、一键外观主题切换与剪贴板历史保留策略。

use gpui::{
    BoxShadow, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, point, prelude::*, px, rgba, svg,
    transparent_black,
};

use crate::gpui_app::backend::RETENTION_OPTIONS;
use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::{ThemeMode, ThemePalette};
use crate::gpui_app::workspace::InterconnectWorkspace;

impl InterconnectWorkspace {
    /// 渲染`通用`设置页。
    pub(super) fn render_control_tab_general(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let div_col = Self::control_row_divider(palette);
        let clear_confirming = self.confirm_token.as_deref() == Some("ctrl_clear_clipboard");

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3p5()
            .child(
                ui_grouped_card(palette)
                    .child(self.render_control_switch_row(
                        "ctrl-autostart-switch",
                        "开机自启动",
                        Some("登录桌面后自动在后台运行"),
                        self.snapshot.autostart_enabled,
                        false,
                        palette,
                        cx.listener(|this, _, _, cx| {
                            let next = !this.snapshot.autostart_enabled;
                            this.snapshot.autostart_enabled = next;
                            cx.notify();
                            let client = this.client.clone();
                            cx.spawn(async move |this, cx| {
                                let res = cx
                                    .background_executor()
                                    .spawn(async move {
                                        let r = client.set_autostart(next);
                                        let snap = client.fetch_snapshot();
                                        (r, snap)
                                    })
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    this.snapshot = res.1;
                                    if let Err(e) = res.0 {
                                        this.show_toast(format!("设置自启失败：{e}"), cx);
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        }),
                    ))
                    .child(self.render_theme_segmented_row(palette, cx)),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(Self::render_control_section_header("剪贴板历史", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(self.render_control_switch_row(
                                "ctrl-persist-switch",
                                "保存剪贴板历史",
                                None,
                                self.snapshot.history_persistence_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot.history_persistence_enabled;
                                    this.snapshot.history_persistence_enabled = next;
                                    if !next {
                                        this.ttl_dropdown_open = false;
                                    }
                                    cx.notify();
                                    let client = this.client.clone();
                                    cx.spawn(async move |this, cx| {
                                        let snap = cx
                                            .background_executor()
                                            .spawn(async move {
                                                let _ = client.set_history_persistence(next);
                                                client.fetch_snapshot()
                                            })
                                            .await;
                                        let _ = this.update(cx, |this, cx| {
                                            this.snapshot = snap;
                                            cx.notify();
                                        });
                                    })
                                    .detach();
                                }),
                            ))
                            .child(self.render_ttl_dropdown_row(div_col, palette, cx))
                            .child(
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
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(px(13.5))
                                                    .text_color(palette.text_primary)
                                                    .child("清空本地历史"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(palette.text_muted)
                                                    .child("仅清除未收藏记录"),
                                            ),
                                    )
                                    .child(
                                        ui_button(
                                            "ctrl-clear-history-btn",
                                            if clear_confirming {
                                                "确认清空"
                                            } else {
                                                "清空"
                                            },
                                            if clear_confirming {
                                                ButtonVariant::DangerTint
                                            } else {
                                                ButtonVariant::Subtle
                                            },
                                            ButtonSize::Sm,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if this.request_confirm("ctrl_clear_clipboard", cx) {
                                                this.clear_history(cx);
                                            }
                                        })),
                                    ),
                            ),
                    ),
            )
    }

    /// 内联三态分段控件（跟随系统 / 浅色 / 深色），一键切换无需展开二级下拉菜单。
    fn render_theme_segmented_row(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let current = self.theme_mode;
        let track_bg = palette.surface_subtle;
        let active_pill_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF1E).into()
        } else {
            palette.elevated_bg
        };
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
                    .text_size(px(13.5))
                    .text_color(palette.text_primary)
                    .child("外观主题"),
            )
            .child(
                div()
                    .h(px(30.0))
                    .p(px(2.5))
                    .rounded(px(8.0))
                    .bg(track_bg)
                    .flex()
                    .items_center()
                    .gap_0p5()
                    .children(options.into_iter().enumerate().map(|(idx, mode)| {
                        let selected = current == mode;
                        div()
                            .id(("ctrl-theme-seg", idx))
                            .h_full()
                            .px_2p5()
                            .rounded(px(6.0))
                            .bg(if selected {
                                active_pill_bg
                            } else {
                                transparent_black()
                            })
                            .when(selected && !palette.is_dark, |el| {
                                el.shadow(vec![BoxShadow {
                                    color: rgba(0x00000014).into(),
                                    blur_radius: px(3.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(1.0)),
                                    inset: false,
                                }])
                            })
                            .cursor_pointer()
                            .hover(move |s| {
                                if selected {
                                    s
                                } else {
                                    s.text_color(palette.text_primary)
                                }
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.theme_mode = mode;
                                crate::gpui_app::theme::set_current_theme_mode(mode);
                                this.theme_dropdown_open = false;
                                cx.notify();
                            }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.0))
                            .font_weight(if selected {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(if selected {
                                palette.text_primary
                            } else {
                                palette.text_secondary
                            })
                            .child(mode.label())
                    })),
            )
    }

    fn render_ttl_dropdown_row(
        &self,
        div_col: gpui::Hsla,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.snapshot.history_persistence_enabled;
        let open = enabled && self.ttl_dropdown_open;
        let pill_bg = palette.subtle_btn_bg;
        let pill_hover = palette.subtle_btn_hover;
        let menu_bg = palette.elevated_bg;
        let menu_border = palette.border;
        let item_hover = palette.surface_hover;
        let current_secs = self.snapshot.history_ttl_seconds;
        let current_label = RETENTION_OPTIONS
            .iter()
            .find(|(s, _)| *s == current_secs)
            .map(|(_, l)| *l)
            .unwrap_or("12 小时");

        div()
            .w_full()
            .py_2p5()
            .min_h(px(44.0))
            .border_b_1()
            .border_color(div_col)
            .when(!enabled, |el| el.opacity(0.45))
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .text_size(px(13.5))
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
                            .rounded(px(7.0))
                            .bg(pill_bg)
                            .when(enabled, |el| {
                                el.cursor_pointer()
                                    .hover(move |s| s.bg(pill_hover))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.theme_dropdown_open = false;
                                        this.ttl_dropdown_open = !this.ttl_dropdown_open;
                                        cx.notify();
                                    }))
                            })
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_size(px(12.5))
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
                            div()
                                .id("ctrl-ttl-dropdown-menu")
                                .occlude()
                                .absolute()
                                .top(px(32.0))
                                .right_0()
                                .w(px(124.0))
                                .p_1()
                                .rounded(px(10.0))
                                .bg(menu_bg)
                                .border_1()
                                .border_color(menu_border)
                                .shadow(vec![BoxShadow {
                                    color: rgba(0x00000026).into(),
                                    blur_radius: px(16.0),
                                    spread_radius: px(0.0),
                                    offset: point(px(0.0), px(6.0)),
                                    inset: false,
                                }])
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .children(RETENTION_OPTIONS.iter().enumerate().map(
                                    |(idx, (secs, label))| {
                                        let is_sel = current_secs == *secs;
                                        let target_secs = *secs;
                                        div()
                                            .id(("ttl-dropdown-opt", idx))
                                            .w_full()
                                            .h(px(30.0))
                                            .px_2p5()
                                            .rounded(px(6.0))
                                            .bg(if is_sel {
                                                item_hover
                                            } else {
                                                transparent_black()
                                            })
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(item_hover))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.snapshot.history_ttl_seconds = target_secs;
                                                this.ttl_dropdown_open = false;
                                                cx.notify();
                                                let client = this.client.clone();
                                                cx.spawn(async move |this, cx| {
                                                    let snap = cx
                                                        .background_executor()
                                                        .spawn(async move {
                                                            let _ =
                                                                client.set_history_ttl(target_secs);
                                                            client.fetch_snapshot()
                                                        })
                                                        .await;
                                                    let _ = this.update(cx, |this, cx| {
                                                        this.snapshot = snap;
                                                        cx.notify();
                                                    });
                                                })
                                                .detach();
                                            }))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .font_weight(if is_sel {
                                                        gpui::FontWeight::SEMIBOLD
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .text_color(palette.text_primary)
                                                    .child(*label),
                                            )
                                            .when(is_sel, |row| {
                                                row.child(
                                                    svg()
                                                        .path("icons/check.svg")
                                                        .size(px(13.0))
                                                        .text_color(palette.accent),
                                                )
                                            })
                                    },
                                )),
                        ))
                    }),
            )
    }
}
