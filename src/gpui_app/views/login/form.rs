//! 账号密码与二次验证表单。输入框持有编辑状态，错误提示独立定位避免推移提交按钮。

use gpui::{
    div, prelude::*, px, svg, Context, CursorStyle, Div, Entity, Focusable, FontWeight,
    MouseButton, Role, Window,
};

use super::{LoginStage, LoginView, TextInput, VerifyChannel};
use crate::gpui_app::components::tokens::{
    FONT_BODY_COMPACT, FONT_CAPTION, FONT_MD, FONT_PAGE_TITLE, RADIUS_SM,
};
use crate::gpui_app::components::{
    ui_button, ui_checkbox, ui_input_frame, ButtonSize, ButtonVariant, CheckboxShape,
    FocusableControlExt, IconButtonExt, InputFrameStyle,
};
use crate::gpui_app::theme::ThemePalette;
use crate::i18n::tr;

impl LoginView {
    pub(super) fn render_form(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.busy_message(cx).is_some();
        let button_label = match (&self.login_stage, busy) {
            (LoginStage::Credentials, true) => tr("登录中…", "Signing in…"),
            (LoginStage::EnterCode(_), true) => tr("验证中…", "Verifying…"),
            (LoginStage::Credentials, false) => tr("登录", "Sign In"),
            (LoginStage::EnterCode(_), false) => tr("验证", "Verify"),
        };
        let has_account_text = !self.account_input.read(cx).text().is_empty();

        let form_title = match self.login_stage {
            LoginStage::Credentials => tr("小米账号登录", "Xiaomi Account Sign In"),
            LoginStage::EnterCode(VerifyChannel::Sms) => tr("短信验证码", "SMS Verification Code"),
            LoginStage::EnterCode(VerifyChannel::Email) => {
                tr("邮箱验证码", "Email Verification Code")
            }
        };

        // 使用外边距做光学上移，同时确保绝对定位的错误提示紧贴提交按钮下方而不被推低。
        let form = div()
            .relative()
            .w_full()
            .mb_3()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(
                div()
                    .debug_selector(|| "login-form-title".into())
                    .mb_5()
                    .text_center()
                    .text_size(px(FONT_PAGE_TITLE))
                    .line_height(px(26.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.login_title)
                    .child(form_title),
            );
        let form = match self.login_stage {
            LoginStage::Credentials => form
                .child(
                    field(&self.account_input, palette, window, cx)
                        .debug_selector(|| "login-account".into())
                        .pr_1p5()
                        .when(has_account_text, |el| {
                            el.child(self.account_clear_button(palette, cx))
                        }),
                )
                .child(
                    field(&self.password_input, palette, window, cx)
                        .debug_selector(|| "login-password".into())
                        .mt_2p5()
                        .pr_1p5()
                        .child(self.visibility_toggle(palette, cx)),
                )
                .child(self.remember_option(palette, window, cx)),
            LoginStage::EnterCode(_) => form.child(
                field(&self.code_input, palette, window, cx)
                    .debug_selector(|| "login-code".into())
                    .pr_2p5()
                    .child(div().w(px(1.0)).h(px(16.0)).flex_shrink_0().bg(palette.border))
                    .child(self.resend_button(palette, busy, cx)),
            ),
        };

        let submit_weak = cx.weak_entity();
        form.child(
            ui_button(
                "login-submit-btn",
                button_label,
                ButtonVariant::Primary,
                ButtonSize::Xl,
                palette,
            )
            .debug_selector(|| "login-submit-btn".into())
            .mt_5()
            .w_full()
            .when(busy, |button| button.opacity(0.65).cursor_default())
            .focusable_control(
                &self.submit_focus,
                4,
                palette.accent,
                window,
                move |_, cx| {
                    let _ = submit_weak.update(cx, |this, cx| this.submit_login_step(cx));
                },
            )
            .on_click(cx.listener(|this, _, _, cx| this.submit_login_step(cx))),
        )
        .when_some(self.login_error.clone(), |form, error| {
            form.child(
                div()
                    .debug_selector(|| "login-error".into())
                    .absolute()
                    .top_full()
                    .left_0()
                    .w_full()
                    .mt_2()
                    .text_center()
                    .text_size(px(FONT_CAPTION))
                    .line_height(px(16.0))
                    .text_color(palette.danger)
                    .child(error),
            )
        })
    }

    fn account_clear_button(
        &self,
        palette: ThemePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("login-account-clear-btn")
            .debug_selector(|| "login-account-clear-btn".into())
            .with_hint(tr("清空账号", "Clear account"), palette)
            .size(px(28.0))
            .flex_shrink_0()
            .rounded(px(RADIUS_SM))
            .cursor_pointer()
            .hover(move |s| s.bg(palette.surface_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                this.account_input.update(cx, |input, cx| input.clear(cx));
                let focus = this.account_input.read(cx).focus_handle(cx);
                focus.focus(window, cx);
                cx.notify();
            }))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .path("icons/close.svg")
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(palette.text_muted),
            )
    }

    fn visibility_toggle(&self, palette: ThemePalette, cx: &mut Context<Self>) -> impl IntoElement {
        let hidden = self.password_input.read(cx).is_obscured();
        let icon = if hidden {
            "icons/eye_closed.svg"
        } else {
            "icons/eye_open.svg"
        };
        let hint = if hidden {
            tr("显示密码", "Show password")
        } else {
            tr("隐藏密码", "Hide password")
        };
        div()
            .id("toggle-pwd-eye-btn")
            .debug_selector(|| "toggle-pwd-eye-btn".into())
            .with_hint(hint, palette)
            .size(px(28.0))
            .flex_shrink_0()
            .rounded(px(RADIUS_SM))
            .cursor_pointer()
            .hover(|s| s.bg(palette.surface_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                this.password_input.update(cx, |i, cx| i.toggle_obscure(cx));
                cx.notify();
            }))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .path(icon)
                    .size(px(16.0))
                    .flex_shrink_0()
                    .text_color(palette.text_muted),
            )
    }

    fn remember_option(
        &self,
        palette: ThemePalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let weak = cx.weak_entity();
        div()
            .id("remember-password-row")
            .debug_selector(|| "remember-password-row".into())
            .role(Role::CheckBox)
            .aria_label(tr("记住密码", "Remember password"))
            .aria_toggled(self.remember_password.into())
            .mt_3()
            .h(px(24.0))
            .pr_1p5()
            .rounded(px(RADIUS_SM))
            .flex()
            .items_center()
            .gap_2()
            .self_start()
            .cursor_pointer()
            .text_size(px(FONT_BODY_COMPACT))
            .text_color(palette.text_secondary)
            .hover(|s| s.text_color(palette.text_primary))
            .focusable_control(
                &self.remember_focus,
                3,
                palette.accent,
                window,
                move |_, cx| {
                    let _ = weak.update(cx, |this, cx| this.toggle_remember_password(cx));
                },
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_remember_password(cx)))
            .child(
                ui_checkbox(
                    "login-remember-chk",
                    self.remember_password,
                    CheckboxShape::Square,
                    palette,
                )
                .when(!self.remember_password, |chk| {
                    chk.border_1().border_color(palette.login_checkbox_border)
                }),
            )
            .child(tr("记住密码", "Remember password"))
    }

    fn resend_button(
        &self,
        palette: ThemePalette,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let seconds = self.resend_cooldown_secs;
        div()
            .id("resend-code-btn")
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2()
            .py_1()
            .rounded_full()
            .text_size(px(FONT_BODY_COMPACT))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.login_subtle)
            .when(seconds == 0 && !busy, |button| {
                button
                    .cursor_pointer()
                    .text_color(palette.login_link)
                    .hover(|s| s.bg(palette.surface_hover))
                    .on_click(cx.listener(|this, _, _, cx| this.resend_verification_code(cx)))
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(if seconds > 0 {
                format!("{seconds}s")
            } else {
                tr("重发", "Resend").into()
            })
    }
}

fn field(
    input: &Entity<TextInput>,
    palette: ThemePalette,
    window: &Window,
    cx: &mut Context<LoginView>,
) -> Div {
    let focus = input.read(cx).focus_handle(cx);
    let focused = focus.is_focused(window);
    ui_input_frame(InputFrameStyle::Login { focused }, palette)
        .pl_3p5()
        .gap_2()
        .cursor(CursorStyle::IBeam)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, _, window, cx| {
                // 点击内边距时立即转移焦点并刷新视图，确保聚焦描边与蓝晕同步更新。
                focus.focus(window, cx);
                window.prevent_default();
                cx.notify();
            }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_size(px(FONT_MD))
                .text_color(palette.text_primary)
                .child(input.clone()),
        )
}
