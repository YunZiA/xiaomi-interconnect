use gpui::{
    Context, Focusable, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, img, prelude::*, px, rgb,
};

use crate::gpui_app::backend::save_login_credentials;
use crate::gpui_app::components::{
    ButtonSize, ButtonVariant, FocusScopeExt, WindowDragExt, ui_button,
};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::workspace::{InterconnectWorkspace, LoginStage, sidebar_icon};

impl InterconnectWorkspace {
    pub(crate) fn render_login_subpage(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stage = self.login_stage.clone();
        let account_focused = self
            .account_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let password_focused = self
            .password_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let code_focused = self
            .code_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let btn_label = match stage {
            LoginStage::Credentials => "登录并连接",
            LoginStage::EnterCode(_) => "验证并登录",
        };
        let close_icon = sidebar_icon(if palette.is_dark {
            "modal_close_dark.png"
        } else {
            "modal_close.png"
        });
        let input_bg: gpui::Hsla = if palette.is_dark {
            rgb(0x28282D).into()
        } else {
            rgb(0xF3F3F6).into()
        };

        div()
            .id("compact-login-root")
            .focus_scope(10, cx)
            .size_full()
            .bg(if palette.is_dark {
                rgb(0x1C1C1F)
            } else {
                rgb(0xFFFFFF)
            })
            .flex()
            .flex_col()
            .justify_between()
            // 1. Top Titlebar (`小米互联` on left, `×` on right, draggable)
            .child(
                div()
                    .id("compact-login-header")
                    .w_full()
                    .h(px(46.0))
                    .pl_4()
                    .pr_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .flex()
                            .items_center()
                            .window_drag_area()
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .text_color(rgb(0x8E8E93))
                                    .child("小米互联"),
                            ),
                    )
                    .child(
                        div()
                            .id("compact-login-close-btn")
                            .w(px(28.0))
                            .h(px(28.0))
                            .rounded(px(7.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, window, _cx| {
                                crate::gpui_app::hide_active_workspace_window(window);
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(close_icon)
                                    .w(px(14.0))
                                    .h(px(14.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            ),
                    ),
            )
            // 2. Center App Icon + Heading + Login Form
            .child(
                div()
                    .w_full()
                    .px_9()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2p5()
                            .child(
                                img(self.icon_path.clone())
                                    .w(px(64.0))
                                    .h(px(64.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(if palette.is_dark {
                                        rgb(0xF5F5F7)
                                    } else {
                                        rgb(0x1A1A1A)
                                    })
                                    .child("登录小米账号"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(rgb(0x8E8E93))
                                    .child("使用与手机相同的小米账号开启跨端协同"),
                            ),
                    )
                    // Credentials / Verification Inputs
                    .when(matches!(stage, LoginStage::Credentials), |el| {
                        let pwd_obscured = self.password_input.read(cx).is_obscured();
                        let eye_icon = sidebar_icon(match (pwd_obscured, palette.is_dark) {
                            (true, false) => "eye_closed.png",
                            (true, true) => "eye_closed_dark.png",
                            (false, false) => "eye_open.png",
                            (false, true) => "eye_open_dark.png",
                        });
                        let remember = self.remember_password;
                        el.child(
                            div()
                                .w_full()
                                .pt_1()
                                .flex()
                                .flex_col()
                                .gap_2p5()
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(38.0))
                                        .px_3p5()
                                        .rounded(px(8.0))
                                        .bg(input_bg)
                                        .border_1()
                                        .border_color(if account_focused {
                                            palette.accent
                                        } else {
                                            gpui::transparent_black()
                                        })
                                        .flex()
                                        .items_center()
                                        .text_size(px(13.5))
                                        .text_color(palette.text_primary)
                                        .child(self.account_input.clone()),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(38.0))
                                        .pl_3p5()
                                        .pr_2()
                                        .rounded(px(8.0))
                                        .bg(input_bg)
                                        .border_1()
                                        .border_color(if password_focused {
                                            palette.accent
                                        } else {
                                            gpui::transparent_black()
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_size(px(13.5))
                                                .text_color(palette.text_primary)
                                                .child(self.password_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .id("toggle-pwd-eye-btn")
                                                .w(px(26.0))
                                                .h(px(26.0))
                                                .flex_shrink_0()
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(palette.surface_hover))
                                                .on_mouse_down(
                                                    MouseButton::Left,
                                                    |_, _, cx| cx.stop_propagation(),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.password_input.update(cx, |i, cx| {
                                                        i.toggle_obscure(cx);
                                                    });
                                                    cx.notify();
                                                }))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    img(eye_icon)
                                                        .w(px(16.0))
                                                        .h(px(16.0))
                                                        .object_fit(gpui::ObjectFit::Contain),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("remember-password-row")
                                        .pt_0p5()
                                        .pl_0p5()
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.remember_password = !this.remember_password;
                                            if !this.remember_password {
                                                let acc = this.account_input.read(cx).text();
                                                save_login_credentials(acc.trim(), "", false);
                                            }
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(15.0))
                                                .h(px(15.0))
                                                .rounded(px(4.0))
                                                .bg(if remember {
                                                    rgb(0x3478F6).into()
                                                } else {
                                                    input_bg
                                                })
                                                .when(!remember, |d| {
                                                    d.border_1().border_color(palette.border)
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(10.5))
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(gpui::white())
                                                .child(if remember { "✓" } else { "" }),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(palette.text_secondary)
                                                .child("记住密码"),
                                        ),
                                ),
                        )
                    })
                    .when(matches!(stage, LoginStage::EnterCode(_)), |el| {
                        let cd = self.resend_cooldown_secs;
                        let resend_label = if cd > 0 {
                            format!("重新发送 ({cd}s)")
                        } else {
                            "重新发送".to_owned()
                        };
                        el.child(
                            div()
                                .w_full()
                                .h(px(38.0))
                                .pl_3p5()
                                .pr_2p5()
                                .rounded(px(8.0))
                                .bg(input_bg)
                                .border_1()
                                .border_color(if code_focused {
                                    palette.accent
                                } else {
                                    gpui::transparent_black()
                                })
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_size(px(13.5))
                                        .text_color(palette.text_primary)
                                        .child(self.code_input.clone()),
                                )
                                .child(
                                    div()
                                        .id("resend-code-btn")
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(6.0))
                                        .when(cd == 0, |d| {
                                            d.cursor_pointer()
                                                .hover(|s| s.bg(palette.surface_hover))
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            |_, _, cx| cx.stop_propagation(),
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.resend_verification_code(cx);
                                        }))
                                        .text_size(px(12.0))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if cd > 0 {
                                            rgb(0x8E8E93)
                                        } else {
                                            rgb(0x3478F6)
                                        })
                                        .child(resend_label),
                                ),
                        )
                    })
                    .when_some(self.login_error.clone(), |el, err| {
                        el.child(
                            div()
                                .w_full()
                                .px_3()
                                .py_1p5()
                                .rounded(px(7.0))
                                .bg(palette.danger_bg)
                                .text_size(px(12.0))
                                .text_color(palette.danger)
                                .child(err),
                        )
                    })
                    // Primary Action Button (`进入小米互联`)
                    .child(
                        ui_button(
                            "login-submit-btn",
                            if self.busy_message.is_some() {
                                "正在连接…"
                            } else {
                                btn_label
                            },
                            ButtonVariant::Primary,
                            ButtonSize::Xl,
                            palette,
                        )
                        .w_full()
                        .mt_1()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_login_step(cx);
                        })),
                    ),
            )
            // 3. Bottom Footer Row
            .child(
                div()
                    .w_full()
                    .pb_6()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .when(!matches!(stage, LoginStage::Credentials), |el| {
                        el.child(
                            div()
                                .id("compact-login-back-credentials")
                                .cursor_pointer()
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(rgb(0x576B95))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.login_stage = LoginStage::Credentials;
                                    this.login_error = None;
                                    cx.notify();
                                }))
                                .child("返回账号登录"),
                        )
                        .child(div().w(px(1.0)).h(px(12.0)).bg(palette.border))
                    })
                    .child(
                        div()
                            .id("compact-login-quit-daemon")
                            .cursor_pointer()
                            .text_size(px(12.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(rgb(0x576B95))
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = this.client.shutdown_service();
                                window.remove_window();
                                cx.quit();
                            }))
                            .child("退出服务"),
                    ),
            )
    }
}
