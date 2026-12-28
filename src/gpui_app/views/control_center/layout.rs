//! 设置弹窗的双栏布局。分类和标题固定，只有当前分页的内容参与滚动。

use gpui::{
    div, point, prelude::*, px, BoxShadow, Context, Div, FontWeight, MouseButton, Role, Stateful,
    Window,
};

use super::{ControlCenterModal, ControlTab};
use crate::gpui_app::components::{
    scroll_view, ui_button, ui_grouped_card, ui_icon_button, ui_modal_dialog, ButtonSize,
    ButtonVariant, IconButtonExt, FONT_BODY_LG, FONT_MD, RADIUS_CARD, RADIUS_CARD_SM,
    RADIUS_DIALOG,
};
use crate::gpui_app::theme::ThemePalette;

const HEADER: f32 = 56.0;
const INSET: f32 = 20.0;

pub(super) fn card(palette: ThemePalette) -> Div {
    ui_grouped_card(palette).bg(if palette.is_dark {
        palette.card_bg
    } else {
        palette.elevated_bg
    })
}

/// 设置分页底部的通栏卡片操作按钮（如「退出登录」「停止并退出」），支持二次确认红色高亮态。
pub(super) fn card_action_button(
    id: &'static str,
    label: &'static str,
    confirm_label: &'static str,
    confirming: bool,
    palette: ThemePalette,
) -> Stateful<Div> {
    ui_button(
        id,
        if confirming { confirm_label } else { label },
        if confirming {
            ButtonVariant::DangerTint
        } else {
            ButtonVariant::Ghost
        },
        ButtonSize::Xl,
        palette,
    )
    .when(!confirming, |button| {
        button
            .bg(if palette.is_dark {
                palette.card_bg
            } else {
                palette.elevated_bg
            })
            .text_color(palette.text_primary)
    })
    .w_full()
    .h(px(48.))
    .text_size(px(FONT_BODY_LG))
    .font_weight(FontWeight::MEDIUM)
    .rounded(px(RADIUS_CARD))
}

fn heading(title: &'static str, palette: ThemePalette) -> Div {
    div()
        .h(px(HEADER))
        .flex_shrink_0()
        .flex()
        .items_center()
        .text_color(palette.text_primary)
        .text_size(px(17.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title)
}

impl ControlCenterModal {
    pub(super) fn render_panel(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = match self.control_tab {
            ControlTab::Account => self
                .render_control_tab_account(palette, window, cx)
                .into_any_element(),
            ControlTab::General => self
                .render_control_tab_general(palette, cx)
                .into_any_element(),
            ControlTab::Interconnect => self
                .render_control_tab_interconnect(palette, cx)
                .into_any_element(),
            ControlTab::Diagnostics if self.logs.open => self.render_logs(palette, cx).into_any_element(),
            ControlTab::Diagnostics => self
                .render_control_tab_diagnostics(palette, cx)
                .into_any_element(),
            ControlTab::About => self
                .render_control_tab_about(palette, cx)
                .into_any_element(),
        };

        let in_logs = self.control_tab == ControlTab::Diagnostics && self.logs.open;
        let header = div()
            .id("control-center-header")
            .flex_shrink_0()
            .px(px(INSET))
            .flex()
            .items_center()
            .gap_2()
            .when(in_logs, |row| {
                row.child(
                    div()
                        .ml_2()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            ui_icon_button(
                                "diag-logs-back",
                                "icons/arrow_left.svg",
                                palette.text_secondary,
                                palette,
                            )
                            .with_hint(
                                crate::i18n::tr("返回诊断", "Back to Diagnostics"),
                                palette,
                            )
                            .debug_selector(|| "diag-logs".into())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_logs(cx);
                                window.focus(&this.focus_handle, cx);
                            })),
                        )
                        .child(
                            heading(crate::i18n::tr("运行日志", "Runtime Logs"), palette)
                                .debug_selector(|| "settings-title".into()),
                        ),
                )
                .child(
                    ui_button(
                        "diag-export",
                        if self.logs.exporting {
                            crate::i18n::tr("导出中…", "Exporting…")
                        } else {
                            crate::i18n::tr("导出诊断包", "Export Diagnostics")
                        },
                        ButtonVariant::Ghost,
                        ButtonSize::Sm,
                        palette,
                    )
                    .debug_selector(|| "diag-export".into())
                    .text_color(palette.accent)
                    .on_click(cx.listener(|this, _, _, cx| this.export_logs(cx))),
                )
            })
            .when(!in_logs, |row| {
                row.child(
                    heading(self.control_tab.title(), palette)
                        // 只给标题留出分组标签和卡片的内边距，关闭按钮仍与卡片右缘对齐。
                        .ml_4()
                        .flex_1()
                        .debug_selector(|| "settings-title".into()),
                )
                .when(self.control_tab == ControlTab::Diagnostics, |row| {
                    row.child(self.copy_all_button(palette, cx))
                })
            })
            .child(
                ui_icon_button(
                    "control-center-close-btn",
                    "icons/close.svg",
                    palette.text_secondary,
                    palette,
                )
                .with_hint(crate::i18n::tr("关闭设置", "Close Settings"), palette)
                .debug_selector(|| "settings-close".into())
                .rounded_full()
                .on_click(cx.listener(|this, _, _, cx| this.close_control_modal(cx))),
            );

        let card = div()
            .id("control-center-card")
            .debug_selector(|| "settings-panel".into())
            .occlude()
            .w(px(664.0))
            .max_w_full()
            .h(px(456.0))
            .max_h_full()
            .rounded(px(RADIUS_DIALOG))
            .bg(if palette.is_dark {
                palette.bg_canvas
            } else {
                palette.card_bg
            })
            .shadow(vec![BoxShadow {
                color: palette.shadow_lg,
                blur_radius: px(24.0),
                spread_radius: px(0.0),
                offset: point(px(0.0), px(6.0)),
                inset: false,
            }])
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .flex()
            .child(self.sidebar(palette, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(div().flex_1().min_h_0().w_full().child(scroll_view(
                        "control-center-scroll",
                        div().px(px(INSET)).pb_5().child(content),
                    ))),
            );

        ui_modal_dialog(
            "control-center-modal-a11y",
            crate::i18n::tr("设置", "Settings"),
            card,
        )
    }

    fn sidebar(&self, palette: ThemePalette, cx: &mut Context<Self>) -> Div {
        use ControlTab::*;
        div()
            .w(px(156.0))
            .flex_shrink_0()
            .h_full()
            .rounded_l(px(RADIUS_DIALOG))
            .bg(if palette.is_dark {
                palette.bg_sidebar
            } else {
                palette.elevated_bg
            })
            .px_2p5()
            .flex()
            .flex_col()
            .child(heading(crate::i18n::tr("设置", "Settings"), palette).pl_3())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .children(
                        [Account, General, Interconnect].map(|tab| self.nav_item(tab, palette, cx)),
                    )
                    .child(div().mx_3().my_2().h(px(1.)).bg(palette.surface_hover))
                    .children([Diagnostics, About].map(|tab| self.nav_item(tab, palette, cx))),
            )
    }

    fn nav_item(
        &self,
        tab: ControlTab,
        palette: ThemePalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = match tab {
            ControlTab::Account => "ctrl-nav-account",
            ControlTab::General => "ctrl-nav-general",
            ControlTab::Interconnect => "ctrl-nav-interconnect",
            ControlTab::Diagnostics => "ctrl-nav-diagnostics",
            ControlTab::About => "ctrl-nav-about",
        };
        let selected = self.control_tab == tab;
        let show_update_badge =
            tab == ControlTab::About && self.snapshot(cx).updater.has_unread_badge();
        div()
            .id(id)
            .debug_selector(|| id.into())
            .role(Role::Tab)
            .aria_selected(selected)
            .aria_label(tab.title())
            .h(px(38.0))
            .rounded(px(RADIUS_CARD_SM))
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .text_size(px(FONT_MD))
            .text_color(palette.sidebar_item_fg)
            .when(selected, |item| {
                item.bg(palette.selection_overlay)
                    .text_color(palette.text_primary)
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!selected, |item| {
                item.hover(move |s| s.bg(palette.sidebar_item_hover_bg))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_tab(tab, cx);
                window.focus(&this.focus_handle, cx);
            }))
            .child(tab.title())
            .when(show_update_badge, |item| {
                item.child(
                    div()
                        .debug_selector(|| "about-update-badge".into())
                        .size(px(6.0))
                        .rounded_full()
                        .bg(palette.accent_solid),
                )
            })
    }
}
