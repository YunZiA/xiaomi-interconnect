use gpui::{
    BoxShadow, Context, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, img, point, prelude::*, px, rgb, rgba,
    transparent_black,
};

use crate::gpui_app::backend::RETENTION_OPTIONS;
use crate::gpui_app::components::{ButtonSize, ButtonVariant, ui_button, ui_grouped_card};
use crate::gpui_app::theme::{ThemeMode, ThemePalette};
use crate::gpui_app::workspace::{InterconnectWorkspace, sidebar_icon_path};

impl InterconnectWorkspace {
    /// Tab 2: `通用` — Autostart, Theme, History Persistence & Retention TTL
    pub(super) fn render_control_tab_general(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let div_col = Self::control_row_divider(palette);

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_4()
            // Section 1: 常规
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(Self::render_control_section_header("常规", palette))
                    .child(
                        ui_grouped_card(palette)
                            .child(self.render_control_switch_row(
                                "ctrl-autostart-switch",
                                "开机自启动",
                                Some("登录桌面时自动在后台启动小米互联服务"),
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
                            .child(self.render_theme_dropdown_row(palette, cx)),
                    ),
            )
            // Section 2: 剪贴板历史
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
                                Some("将本机与跨端剪贴板记录保存在本地数据库"),
                                self.snapshot.history_persistence_enabled,
                                false,
                                palette,
                                cx.listener(|this, _, _, cx| {
                                    let next = !this.snapshot.history_persistence_enabled;
                                    this.snapshot.history_persistence_enabled = next;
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
                                    .py_3()
                                    .min_h(px(50.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .text_color(if palette.is_dark {
                                                rgb(0xF5F5F7)
                                            } else {
                                                rgb(0x1D1D1F)
                                            })
                                            .child("清空本地剪贴板历史"),
                                    )
                                    .child(
                                        ui_button(
                                            "ctrl-clear-history-btn",
                                            "立即清空",
                                            ButtonVariant::DangerTint,
                                            ButtonSize::Md,
                                            palette,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_history(cx);
                                        })),
                                    ),
                            ),
                    ),
            )
    }

    fn render_theme_dropdown_row(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let circle_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF16).into()
        } else {
            rgb(0xEAEAEF).into()
        };
        let circle_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF24).into()
        } else {
            rgb(0xDDDDE4).into()
        };
        let menu_bg = if palette.is_dark {
            rgb(0x2E2E34)
        } else {
            rgb(0xFFFFFF)
        };
        let menu_border: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgb(0xE2E2E6).into()
        };
        let item_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF14).into()
        } else {
            rgb(0xEDEDEF).into()
        };
        let chevrons_icon = sidebar_icon_path(if palette.is_dark {
            "select_chevrons_dark.png"
        } else {
            "select_chevrons.png"
        });
        let open = self.theme_dropdown_open;
        let current = self.theme_mode;

        div()
            .w_full()
            .py_3()
            .min_h(px(50.0))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(14.0))
                    .text_color(if palette.is_dark {
                        rgb(0xF5F5F7)
                    } else {
                        rgb(0x1D1D1F)
                    })
                    .child("外观主题"),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("ctrl-theme-select-btn")
                            .py_1()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ttl_dropdown_open = false;
                                this.theme_dropdown_open = !this.theme_dropdown_open;
                                cx.notify();
                            }))
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if palette.is_dark {
                                        rgb(0xF5F5F7)
                                    } else {
                                        rgb(0x1D1D1F)
                                    })
                                    .child(current.label()),
                            )
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .rounded_full()
                                    .bg(circle_bg)
                                    .hover(move |s| s.bg(circle_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(chevrons_icon)
                                            .w(px(13.0))
                                            .h(px(13.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            ),
                    )
                    .when(open, |el| {
                        let options = [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark];
                        el.child(deferred(
                            div()
                                .id("ctrl-theme-dropdown-menu")
                                .occlude()
                                .absolute()
                                .top(px(34.0))
                                .right_0()
                                .w(px(128.0))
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
                                .children(options.into_iter().enumerate().map(|(idx, mode)| {
                                    let is_sel = current == mode;
                                    div()
                                        .id(("theme-dropdown-opt", idx))
                                        .w_full()
                                        .h(px(32.0))
                                        .px_2p5()
                                        .rounded(px(7.0))
                                        .bg(if is_sel {
                                            item_hover
                                        } else {
                                            transparent_black()
                                        })
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(item_hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.theme_mode = mode;
                                            this.theme_dropdown_open = false;
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(if is_sel {
                                                    gpui::FontWeight::BOLD
                                                } else {
                                                    gpui::FontWeight::NORMAL
                                                })
                                                .text_color(if palette.is_dark {
                                                    rgb(0xF5F5F7)
                                                } else {
                                                    rgb(0x1D1D1F)
                                                })
                                                .child(mode.label()),
                                        )
                                        .when(is_sel, |row| {
                                            row.child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_color(if palette.is_dark {
                                                        rgb(0xF5F5F7)
                                                    } else {
                                                        rgb(0x1D1D1F)
                                                    })
                                                    .child("✓"),
                                            )
                                        })
                                })),
                        ))
                    }),
            )
    }

    fn render_ttl_dropdown_row(
        &self,
        div_col: gpui::Hsla,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let circle_bg: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF16).into()
        } else {
            rgb(0xEAEAEF).into()
        };
        let circle_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF24).into()
        } else {
            rgb(0xDDDDE4).into()
        };
        let menu_bg = if palette.is_dark {
            rgb(0x2E2E34)
        } else {
            rgb(0xFFFFFF)
        };
        let menu_border: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF18).into()
        } else {
            rgb(0xE2E2E6).into()
        };
        let item_hover: gpui::Hsla = if palette.is_dark {
            rgba(0xFFFFFF14).into()
        } else {
            rgb(0xEDEDEF).into()
        };
        let chevrons_icon = sidebar_icon_path(if palette.is_dark {
            "select_chevrons_dark.png"
        } else {
            "select_chevrons.png"
        });
        let open = self.ttl_dropdown_open;
        let current_secs = self.snapshot.history_ttl_seconds;
        let current_label = RETENTION_OPTIONS
            .iter()
            .find(|(s, _)| *s == current_secs)
            .map(|(_, l)| *l)
            .unwrap_or("12 小时");

        div()
            .w_full()
            .py_3()
            .min_h(px(50.0))
            .border_b_1()
            .border_color(div_col)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(14.0))
                    .text_color(if palette.is_dark {
                        rgb(0xF5F5F7)
                    } else {
                        rgb(0x1D1D1F)
                    })
                    .child("历史保留时长"),
            )
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("ctrl-ttl-select-btn")
                            .py_1()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.theme_dropdown_open = false;
                                this.ttl_dropdown_open = !this.ttl_dropdown_open;
                                cx.notify();
                            }))
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if palette.is_dark {
                                        rgb(0xF5F5F7)
                                    } else {
                                        rgb(0x1D1D1F)
                                    })
                                    .child(current_label),
                            )
                            .child(
                                div()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .rounded_full()
                                    .bg(circle_bg)
                                    .hover(move |s| s.bg(circle_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        img(chevrons_icon)
                                            .w(px(13.0))
                                            .h(px(13.0))
                                            .object_fit(gpui::ObjectFit::Contain),
                                    ),
                            ),
                    )
                    .when(open, |el| {
                        el.child(deferred(
                            div()
                                .id("ctrl-ttl-dropdown-menu")
                                .occlude()
                                .absolute()
                                .top(px(34.0))
                                .right_0()
                                .w(px(128.0))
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
                                            .h(px(32.0))
                                            .px_2p5()
                                            .rounded(px(7.0))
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
                                                            let _ = client
                                                                .set_history_ttl(target_secs);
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
                                                    .text_size(px(13.0))
                                                    .font_weight(if is_sel {
                                                        gpui::FontWeight::BOLD
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .text_color(if palette.is_dark {
                                                        rgb(0xF5F5F7)
                                                    } else {
                                                        rgb(0x1D1D1F)
                                                    })
                                                    .child(*label),
                                            )
                                            .when(is_sel, |row| {
                                                row.child(
                                                    div()
                                                        .text_size(px(12.0))
                                                        .font_weight(gpui::FontWeight::BOLD)
                                                        .text_color(if palette.is_dark {
                                                            rgb(0xF5F5F7)
                                                        } else {
                                                            rgb(0x1D1D1F)
                                                        })
                                                        .child("✓"),
                                                )
                                            })
                                    },
                                )),
                        ))
                    }),
            )
    }
}
