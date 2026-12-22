use crate::gpui_app::components::tokens::{FONT_BODY_LG, FONT_BODY_SM, FONT_CAPTION, FONT_MD, RADIUS_CONTROL, RADIUS_SM};
use gpui::{
    div, img, prelude::*, px, Context, Focusable, InteractiveElement, IntoElement, MouseButton,
    ParentElement, StatefulInteractiveElement, Styled, Window,
};

use crate::gpui_app::assets::{app_icon, sidebar_icon};
use crate::application_api::{LoginAction, LoginOutcome, LoginSession, VerifyChannel};
use crate::gpui_app::components::{
    ui_button, ui_checkbox, ui_icon_button, ButtonSize, ButtonVariant, CheckboxShape,
    FocusScopeExt, InputFrameStyle, WindowDragExt, ui_input_frame,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::theme::ThemePalette;
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use gpui::{Entity, Render};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoginStage {
    Credentials,
    EnterCode(VerifyChannel),
}

pub(crate) struct LoginView {
    services: ViewServices,
    confirm: ConfirmGuard,
    active: bool,
    remember_password: bool,
    resend_cooldown_secs: u32,
    login_stage: LoginStage,
    login_error: Option<String>,
    login_session: LoginSession,
    account_input: Entity<TextInput>,
    password_input: Entity<TextInput>,
    code_input: Entity<TextInput>,
}
impl_page_services!(LoginView);

impl LoginView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let account_input =
            cx.new(|cx| TextInput::new(cx, "手机号 / 邮箱 / 小米 ID", false).with_tab_index(1));
        let password_input =
            cx.new(|cx| TextInput::new(cx, "请输入小米账号密码", true).with_tab_index(2));
        let code_input =
            cx.new(|cx| TextInput::new(cx, "请输入 6 位验证码", false).with_tab_index(3));
        cx.subscribe(&password_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_login_step(cx);
            }
        })
        .detach();

        cx.subscribe(&code_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(_) = event {
                this.submit_login_step(cx);
            }
        })
        .detach();

        services.observe_domains(&[crate::application_api::events::Domain::Account], cx);
        let login_session = services.client.account().login_session();
        Self {
            services,
            confirm: ConfirmGuard::default(),
            active: false,
            remember_password: true,
            resend_cooldown_secs: 0,
            login_stage: LoginStage::Credentials,
            login_error: None,
            login_session,
            account_input,
            password_input,
            code_input,
        }
    }
    /// 启动时迁移旧登录缓存；只有需要登录时才读取系统密钥环。
    pub(crate) fn initialize_saved_login(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        cx.background_executor()
            .spawn(async move {
                if let Err(error) = client.account().migrate_saved_login().await {
                    tracing::warn!(%error, "迁移旧版登录缓存失败，请重新输入密码");
                }
            })
            .detach();
        if !self.snapshot(cx).logged_in {
            self.on_activate(cx);
        }
    }
    fn open_login_view(&mut self, cx: &mut Context<Self>) {
        self.login_stage = LoginStage::Credentials;
        self.login_error = None;
        let (saved_acc, saved_rem) = self.client.account().load_saved_login_metadata();
        self.remember_password = saved_rem;
        if !saved_acc.is_empty() {
            self.account_input
                .update(cx, |i, cx| i.set_text(saved_acc, cx));
        }
        self.password_input.update(cx, |input, cx| input.clear(cx));
        self.code_input.update(cx, |input, cx| input.clear(cx));
        self.login_session = self.client.account().login_session();
        self.active = true;
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let Ok((account, password, remember)) = client.account().load_saved_login_credentials().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.active
                    && matches!(this.login_stage, LoginStage::Credentials)
                    && this.account_input.read(cx).text() == account
                    && this.password_input.read(cx).text().is_empty()
                    && this.remember_password
                    && remember
                {
                    this.password_input
                        .update(cx, |input, cx| input.set_text(password, cx));
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn submit_login_step(&mut self, cx: &mut Context<Self>) {
        if self.busy_message(cx).is_some() {
            return;
        }
        let stage = self.login_stage.clone();
        let account = self.account_input.read(cx).text();
        let password = self.password_input.read(cx).text();
        let code = self.code_input.read(cx).text();

        if matches!(stage, LoginStage::Credentials)
            && (account.trim().is_empty() || password.is_empty())
        {
            self.login_error = Some("请输入小米账号和密码".to_owned());
            cx.notify();
            return;
        }
        if matches!(stage, LoginStage::EnterCode(_)) && code.trim().is_empty() {
            self.login_error = Some("请输入收到的验证码".to_owned());
            cx.notify();
            return;
        }
        let action = match stage {
            LoginStage::Credentials => LoginAction::SignIn,
            LoginStage::EnterCode(_) => LoginAction::Verify(code),
        };
        self.request_login(action, account, password, cx);
    }

    fn request_login(&mut self, action: LoginAction, account: String, secret: String, cx: &mut Context<Self>) {
        let remember = self.remember_password;
        let resend = matches!(action, LoginAction::Resend);
        self.login_error = None;
        let message = if resend { "正在重新发送验证码…" } else { "正在连接小米账号服务…" };
        self.set_busy_message(Some(message.into()), cx);
        cx.notify();
        let session = self.login_session.clone();
        cx.spawn(async move |this, cx| {
            let outcome = session.submit(action, account, secret, remember).await;

            let _ = this.update(cx, |this, cx| {
                this.set_busy_message(None, cx);
                this.align_account(cx);
                match outcome {
                    Ok(LoginOutcome::Authenticated) => {
                        this.password_input.update(cx, |i, cx| i.clear(cx));
                        this.code_input.update(cx, |i, cx| i.clear(cx));
                        this.active = false;
                        cx.emit(PageEvent::CloseLogin);
                        this.show_toast("小米账号已连接并开启同步", cx);
                        this.sync_cloud_all(cx);
                    }
                    Ok(LoginOutcome::CodeSent { channel, cooldown_secs, rate_limited }) => {
                        this.login_stage = LoginStage::EnterCode(channel);
                        this.start_resend_countdown(cooldown_secs, cx);
                        if rate_limited {
                            this.login_error = Some(format!(
                                "请直接输入已收到的验证码，或等待 {cooldown_secs} 秒后点击「重新发送」"
                            ));
                        } else if resend {
                            this.code_input.update(cx, |i, cx| i.clear(cx));
                            this.show_toast("验证码已重新发送，请查收", cx);
                        } else {
                            this.show_toast("验证码已发送，请查收", cx);
                        }
                    }
                    Err(err) => {
                        this.login_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_resend_countdown(&mut self, secs: u32, cx: &mut Context<Self>) {
        let already_ticking = self.resend_cooldown_secs > 0;
        self.resend_cooldown_secs = secs.max(1);
        cx.notify();
        if already_ticking {
            return;
        }
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let keep_going = this
                .update(cx, |this, cx| {
                    if this.resend_cooldown_secs > 0 {
                        this.resend_cooldown_secs -= 1;
                        cx.notify();
                        this.resend_cooldown_secs > 0
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();
    }

    pub(crate) fn resend_verification_code(&mut self, cx: &mut Context<Self>) {
        if self.busy_message(cx).is_some() || self.resend_cooldown_secs > 0 {
            return;
        }
        let account = self.account_input.read(cx).text();
        let password = self.password_input.read(cx).text();
        self.request_login(LoginAction::Resend, account, password, cx);
    }
}
impl WorkspacePage for LoginView {
    fn on_activate(&mut self, cx: &mut Context<Self>) {
        if self.active {
            return;
        }
        if self.busy_message(cx).is_some() {
            self.active = true;
            cx.notify();
        } else {
            self.open_login_view(cx);
        }
    }
    fn on_deactivate(&mut self, cx: &mut Context<Self>) {
        self.active = false;
        self.confirm.clear();
        cx.notify();
    }
}
impl Render for LoginView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ThemePalette::resolve(
            crate::gpui_app::theme::current_theme_mode(),
            window.appearance(),
        );
        self.render_login_subpage(palette, window, cx)
    }
}

impl LoginView {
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
        let code_focused = self.code_input.read(cx).focus_handle(cx).is_focused(window);
        let btn_label = match stage {
            LoginStage::Credentials => "登录并连接",
            LoginStage::EnterCode(_) => "验证并登录",
        };
        div()
            .id("compact-login-root")
            .focus_scope(10, cx)
            .size_full()
            .bg(palette.login_bg)
            .flex()
            .flex_col()
            .justify_between()
            // 顶栏：标题、关闭按钮和拖动区域。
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
                                    .text_size(px(FONT_BODY_LG))
                                    .text_color(palette.login_subtle)
                                    .child("小米互联"),
                            ),
                    )
                    .child(
                        ui_icon_button(
                            "compact-login-close-btn",
                            "icons/close.svg",
                            palette.text_secondary,
                            palette,
                        )
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(|_, window, _cx| {
                            crate::gpui_app::hide_active_workspace_window(window);
                        }),
                    ),
            )
            // 应用图标、标题与登录表单。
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
                                img(app_icon())
                                    .w(px(64.0))
                                    .h(px(64.0))
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .text_size(px(18.0))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(palette.login_title)
                                    .child("登录小米账号"),
                            )
                            .child(
                                div()
                                    .text_size(px(FONT_CAPTION))
                                    .text_color(palette.login_subtle)
                                    .child("使用与手机相同的小米账号开启跨端协同"),
                            ),
                    )
                    // 账号密码或验证码输入框。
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
                                    ui_input_frame(InputFrameStyle::Login { focused: account_focused }, palette)
                                        .px_3p5()
                                        .text_size(px(FONT_MD))
                                        .text_color(palette.text_primary)
                                        .child(self.account_input.clone()),
                                )
                                .child(
                                    ui_input_frame(InputFrameStyle::Login { focused: password_focused }, palette)
                                        .pl_3p5()
                                        .pr_2()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .text_size(px(FONT_MD))
                                                .text_color(palette.text_primary)
                                                .child(self.password_input.clone()),
                                        )
                                        .child(
                                            div()
                                                .id("toggle-pwd-eye-btn")
                                                .w(px(26.0))
                                                .h(px(26.0))
                                                .flex_shrink_0()
                                                .rounded(px(RADIUS_SM))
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
                                                let client = this.client.clone();
                                                cx.background_executor().spawn(async move {
                                                    if let Err(error) = client.account().forget_saved_password(acc).await {
                                                        tracing::warn!(%error, "无法清理系统密钥环中的已记忆密码");
                                                    }
                                                }).detach();
                                            }
                                            cx.notify();
                                        }))
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(ui_checkbox(
                                            "login-remember-chk",
                                            remember,
                                            CheckboxShape::Square,
                                            palette,
                                        ))
                                        .child(
                                            div()
                                                .text_size(px(FONT_BODY_SM))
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
                            ui_input_frame(InputFrameStyle::Login { focused: code_focused }, palette)
                                .pl_3p5()
                                .pr_2p5()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_size(px(FONT_MD))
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
                                        .rounded(px(RADIUS_SM))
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
                                        .text_size(px(FONT_CAPTION))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(if cd > 0 {
                                            palette.login_subtle
                                        } else {
                                            palette.accent_solid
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
                                .rounded(px(RADIUS_CONTROL))
                                .bg(palette.danger_bg)
                                .text_size(px(FONT_CAPTION))
                                .text_color(palette.danger)
                                .child(err),
                        )
                    })
                    // 登录主操作按钮。
                    .child(
                        ui_button(
                            "login-submit-btn",
                            if self.busy_message(cx).is_some() {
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
            // 底部辅助操作。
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
                                .text_size(px(FONT_BODY_SM))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(palette.login_link)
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
                            .text_size(px(FONT_BODY_SM))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(palette.login_link)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.client.system().shutdown();
                                window.remove_window();
                                cx.quit();
                            }))
                            .child("退出服务"),
                    ),
            )
    }
}
