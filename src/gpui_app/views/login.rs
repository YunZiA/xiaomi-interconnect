//! 小米账号登录页：默认展示扫码登录，并支持切换至账号密码与二次验证码登录。

use std::sync::Arc;
use std::time::Duration;

use gpui::{prelude::*, Context, Entity, FocusHandle, Focusable, Window};

use crate::application_api::{
    AppError, LoginAction, LoginOutcome, LoginSession, QrCodeChallenge, QrImageFormat,
    QrLoginSession, QrWaitOutcome, VerifyChannel,
};
use crate::gpui_app::store::{ConfirmGuard, ViewServices};
use crate::gpui_app::text_input::{TextInput, TextInputEvent};
use crate::gpui_app::views::page::{impl_page_services, PageEvent, WorkspacePage};
use crate::i18n::tr;

mod form;
mod layout;
#[cfg(test)]
mod layout_tests;
mod qr;

/// 登录方式切换枚举，默认优先使用手机扫码登录。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LoginMode {
    #[default]
    Qr,
    Password,
}

/// 扫码登录界面的五态展示模型。
#[derive(Clone)]
enum QrUiState {
    Loading,
    Ready {
        image: Arc<gpui::Image>,
    },
    Expired {
        image: Option<Arc<gpui::Image>>,
    },
    Cancelled {
        image: Option<Arc<gpui::Image>>,
    },
    Failed {
        image: Option<Arc<gpui::Image>>,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoginStage {
    Credentials,
    EnterCode(VerifyChannel),
}

/// 已保存登录凭据的四态懒加载状态机，避免切换模式重复查密钥环或在非活跃期滞留明文密码。
enum SavedCredentialsState {
    Unloaded,
    Loading,
    LoadedPendingFill {
        account: String,
        password: String,
        remember: bool,
    },
    Consumed,
}

pub(crate) struct LoginView {
    services: ViewServices,
    confirm: ConfirmGuard,
    active: bool,
    login_mode: LoginMode,
    qr_state: QrUiState,
    /// 单调递增的扫码代次，用于丢弃已被取消或切换后迟到的异步回调。
    qr_epoch: u64,
    qr_session: Option<QrLoginSession>,
    /// 单调递增的密码/验证码登录尝试代次，用于丢弃迟到或已失效的登录异步回写。
    login_attempt_epoch: u64,
    /// 当前登录页激活周期内的密钥环凭据懒加载状态。
    saved_credentials: SavedCredentialsState,
    remember_password: bool,
    resend_cooldown_secs: u32,
    login_stage: LoginStage,
    login_error: Option<String>,
    login_session: LoginSession,
    account_input: Entity<TextInput>,
    password_input: Entity<TextInput>,
    code_input: Entity<TextInput>,
    root_focus: FocusHandle,
    qr_refresh_focus: FocusHandle,
    remember_focus: FocusHandle,
    submit_focus: FocusHandle,
    mode_switch_focus: FocusHandle,
}
impl_page_services!(LoginView);

impl LoginView {
    pub(crate) fn new(services: ViewServices, cx: &mut Context<Self>) -> Self {
        let account_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("小米账号", "Xiaomi Account"), false)
                .with_tab_index(1)
        });
        let password_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("密码", "Password"), true).with_tab_index(2)
        });
        let code_input = cx.new(|cx| {
            TextInput::new_localized(cx, || tr("6 位验证码", "6-digit code"), false)
                .with_tab_index(3)
        });
        // 监听账号框内容变化，确保右侧一键清空按钮即时显隐。
        cx.subscribe(&account_input, |_, _, event: &TextInputEvent, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        })
        .detach();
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
            login_mode: LoginMode::Qr,
            qr_state: QrUiState::Loading,
            qr_epoch: 0,
            qr_session: None,
            login_attempt_epoch: 0,
            saved_credentials: SavedCredentialsState::Unloaded,
            remember_password: true,
            resend_cooldown_secs: 0,
            login_stage: LoginStage::Credentials,
            login_error: None,
            login_session,
            account_input,
            password_input,
            code_input,
            root_focus: cx.focus_handle(),
            qr_refresh_focus: cx.focus_handle(),
            remember_focus: cx.focus_handle(),
            submit_focus: cx.focus_handle(),
            mode_switch_focus: cx.focus_handle(),
        }
    }

    /// 启动时迁移旧登录缓存；未登录时激活登录页（默认进入扫码模式，不主动触发密钥环读取）。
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

    /// 取消当前在途扫码会话并推进代次，确保旧异步任务回写被忽略。
    fn cancel_qr_session(&mut self) {
        self.qr_epoch = self.qr_epoch.wrapping_add(1);
        if let Some(session) = self.qr_session.take() {
            session.cancel();
        }
    }

    fn map_qr_image(challenge: QrCodeChallenge) -> Arc<gpui::Image> {
        let format = match challenge.image_format {
            QrImageFormat::Png => gpui::ImageFormat::Png,
            QrImageFormat::Jpeg => gpui::ImageFormat::Jpeg,
            QrImageFormat::Webp => gpui::ImageFormat::Webp,
            QrImageFormat::Gif => gpui::ImageFormat::Gif,
        };
        Arc::new(gpui::Image::from_bytes(
            format,
            challenge.image_bytes.to_vec(),
        ))
    }

    /// 发起新一轮扫码登录：拉取二维码并在有效代次内等待手机确认授权。
    pub(crate) fn start_qr_login(&mut self, cx: &mut Context<Self>) {
        self.cancel_qr_session();
        let epoch = self.qr_epoch;
        self.qr_state = QrUiState::Loading;
        let session = self.client.account().qr_login_session();
        let start_fut = session.start();
        self.qr_session = Some(session);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let start_result = start_fut.await;
            let wait_pair = match this.update(cx, |this, cx| {
                if !this.active || this.login_mode != LoginMode::Qr || this.qr_epoch != epoch {
                    return None;
                }
                match start_result {
                    Ok(challenge) => {
                        let image = Self::map_qr_image(challenge);
                        this.qr_state = QrUiState::Ready {
                            image: image.clone(),
                        };
                        cx.notify();
                        this.qr_session
                            .as_ref()
                            .map(|session| (session.wait_for_authentication(), image))
                    }
                    Err(AppError::Cancelled) => {
                        this.qr_session = None;
                        this.qr_state = QrUiState::Cancelled { image: None };
                        cx.notify();
                        None
                    }
                    Err(err) => {
                        this.qr_session = None;
                        this.qr_state = QrUiState::Failed {
                            image: None,
                            message: err.to_string(),
                        };
                        cx.notify();
                        None
                    }
                }
            }) {
                Ok(Some(pair)) => pair,
                _ => return,
            };

            let (wait_fut, image) = wait_pair;
            let wait_result = wait_fut.await;

            let _ = this.update(cx, |this, cx| {
                if !this.active || this.login_mode != LoginMode::Qr || this.qr_epoch != epoch {
                    return;
                }
                match wait_result {
                    Ok(QrWaitOutcome::Authenticated) => {
                        this.cancel_qr_session();
                        this.clear_sensitive_inputs(cx);
                        this.active = false;
                        this.align_account(cx);
                        cx.emit(PageEvent::CloseLogin);
                    }
                    Ok(QrWaitOutcome::Expired) => {
                        this.qr_session = None;
                        this.qr_state = QrUiState::Expired { image: Some(image) };
                    }
                    Ok(QrWaitOutcome::Cancelled) | Err(AppError::Cancelled) => {
                        this.qr_session = None;
                        this.qr_state = QrUiState::Cancelled { image: Some(image) };
                    }
                    Err(err) => {
                        this.qr_session = None;
                        this.qr_state = QrUiState::Failed {
                            image: Some(image),
                            message: err.to_string(),
                        };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 切入密码登录模式时按需加载已保存的账号元数据与密钥环密码，并在四态机内一次性消费。
    fn ensure_saved_login_loaded(&mut self, cx: &mut Context<Self>) {
        match std::mem::replace(&mut self.saved_credentials, SavedCredentialsState::Consumed) {
            SavedCredentialsState::Loading => {
                self.saved_credentials = SavedCredentialsState::Loading;
                return;
            }
            SavedCredentialsState::Consumed => {
                return;
            }
            SavedCredentialsState::LoadedPendingFill {
                account,
                password,
                remember,
            } => {
                if self.account_input.read(cx).text() == account
                    && self.password_input.read(cx).text().is_empty()
                    && self.remember_password
                    && remember
                {
                    self.password_input
                        .update(cx, |input, cx| input.set_text(password, cx));
                }
                return;
            }
            SavedCredentialsState::Unloaded => {
                self.saved_credentials = SavedCredentialsState::Loading;
            }
        }
        let (saved_acc, saved_rem) = self.client.account().load_saved_login_metadata();
        self.remember_password = saved_rem;
        if !saved_acc.is_empty() {
            self.account_input
                .update(cx, |i, cx| i.set_text(saved_acc, cx));
        }
        let client = self.client.clone();
        cx.spawn(async move |this, cx| {
            let result = client.account().load_saved_login_credentials().await;
            let _ = this.update(cx, |this, cx| {
                if !matches!(this.saved_credentials, SavedCredentialsState::Loading) {
                    return;
                }
                let Ok((account, password, remember)) = result else {
                    this.saved_credentials = SavedCredentialsState::Unloaded;
                    return;
                };
                if !this.active {
                    this.saved_credentials = SavedCredentialsState::Unloaded;
                    return;
                }
                if this.login_mode == LoginMode::Password
                    && matches!(this.login_stage, LoginStage::Credentials)
                {
                    if this.account_input.read(cx).text() == account
                        && this.password_input.read(cx).text().is_empty()
                        && this.remember_password
                        && remember
                    {
                        this.password_input
                            .update(cx, |input, cx| input.set_text(password, cx));
                    }
                    this.saved_credentials = SavedCredentialsState::Consumed;
                } else {
                    this.saved_credentials = SavedCredentialsState::LoadedPendingFill {
                        account,
                        password,
                        remember,
                    };
                }
            });
        })
        .detach();
    }

    /// 底部模式切换或验证码页返回统一入口；切入密码模式时主动聚焦账号输入框。
    pub(super) fn activate_footer_switch(
        &mut self,
        target: Option<LoginMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy_message(cx).is_some() {
            return;
        }
        if let Some(mode) = target {
            self.switch_login_mode(mode, cx);
            if mode == LoginMode::Password {
                let focus = self.account_input.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
            }
        } else {
            self.login_attempt_epoch = self.login_attempt_epoch.wrapping_add(1);
            self.login_stage = LoginStage::Credentials;
            self.login_error = None;
            let focus = self.account_input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            cx.notify();
        }
    }

    /// 单源切换「记住密码」勾选状态，取消勾选时同步清理系统密钥环凭据。
    pub(super) fn toggle_remember_password(&mut self, cx: &mut Context<Self>) {
        self.remember_password = !self.remember_password;
        if !self.remember_password {
            self.saved_credentials = SavedCredentialsState::Unloaded;
            let acc = self.account_input.read(cx).text();
            let client = self.client.clone();
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = client.account().forget_saved_password(acc).await {
                        tracing::warn!(%error, "无法清理系统密钥环中的已记忆密码");
                    }
                })
                .detach();
        }
        cx.notify();
    }

    fn switch_login_mode(&mut self, mode: LoginMode, cx: &mut Context<Self>) {
        if self.busy_message(cx).is_some() || self.login_mode == mode {
            return;
        }
        self.login_mode = mode;
        self.login_error = None;
        match mode {
            LoginMode::Password => {
                self.cancel_qr_session();
                self.ensure_saved_login_loaded(cx);
                cx.notify();
            }
            LoginMode::Qr => {
                self.start_qr_login(cx);
            }
        }
    }

    /// 清空密码与验证码输入（含撤销栈）、恢复密码遮罩并释放待回填凭据缓存。
    fn clear_sensitive_inputs(&mut self, cx: &mut Context<Self>) {
        self.password_input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_obscured(true, cx);
        });
        self.code_input.update(cx, |input, cx| input.clear(cx));
        self.saved_credentials = SavedCredentialsState::Unloaded;
    }

    fn open_login_view(&mut self, cx: &mut Context<Self>) {
        self.login_attempt_epoch = self.login_attempt_epoch.wrapping_add(1);
        self.set_busy_message(None, cx);
        self.login_mode = LoginMode::Qr;
        self.login_stage = LoginStage::Credentials;
        self.login_error = None;
        self.clear_sensitive_inputs(cx);
        self.login_session = self.client.account().login_session();
        self.active = true;
        self.start_qr_login(cx);
    }

    /// 窗口隐藏、关闭或退出时立即中止扫码轮询，避免后台空转。
    pub(crate) fn on_window_hidden(&mut self, cx: &mut Context<Self>) {
        self.cancel_qr_session();
        cx.notify();
    }

    /// 窗口重新显示时若仍处于激活的扫码登录态，则重新发起扫码会话。
    pub(crate) fn on_window_shown(&mut self, cx: &mut Context<Self>) {
        if self.active && self.login_mode == LoginMode::Qr && self.qr_session.is_none() {
            self.start_qr_login(cx);
        }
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
            self.login_error = Some(
                tr(
                    "请输入小米账号和密码",
                    "Please enter your Xiaomi Account and password",
                )
                .to_owned(),
            );
            cx.notify();
            return;
        }
        if matches!(stage, LoginStage::EnterCode(_)) && code.trim().is_empty() {
            self.login_error =
                Some(tr("请输入收到的验证码", "Please enter the verification code").to_owned());
            cx.notify();
            return;
        }
        let action = match stage {
            LoginStage::Credentials => LoginAction::SignIn,
            LoginStage::EnterCode(_) => LoginAction::Verify(code),
        };
        self.request_login(action, account, password, cx);
    }

    fn request_login(
        &mut self,
        action: LoginAction,
        account: String,
        secret: String,
        cx: &mut Context<Self>,
    ) {
        self.login_attempt_epoch = self.login_attempt_epoch.wrapping_add(1);
        let attempt_epoch = self.login_attempt_epoch;
        let remember = self.remember_password;
        let resend = matches!(action, LoginAction::Resend);
        self.login_error = None;
        let message = if resend {
            tr("正在重新发送验证码…", "Resending verification code…")
        } else {
            tr("正在连接小米账号服务…", "Connecting to Xiaomi Account…")
        };
        self.set_busy_message(Some(message.into()), cx);
        cx.notify();
        let session = self.login_session.clone();
        cx.spawn(async move |this, cx| {
            let outcome = session.submit(action, account, secret, remember).await;

            let _ = this.update(cx, |this, cx| {
                if this.login_attempt_epoch != attempt_epoch {
                    return;
                }
                this.set_busy_message(None, cx);
                match outcome {
                    Ok(LoginOutcome::Authenticated) => {
                        this.cancel_qr_session();
                        this.clear_sensitive_inputs(cx);
                        this.active = false;
                        this.align_account(cx);
                        cx.emit(PageEvent::CloseLogin);
                    }
                    Ok(LoginOutcome::CodeSent {
                        channel,
                        cooldown_secs,
                        rate_limited,
                    }) => {
                        this.login_stage = LoginStage::EnterCode(channel);
                        this.start_resend_countdown(cooldown_secs, cx);
                        if rate_limited {
                            this.login_error = Some(
                                tr("请使用已收到的验证码", "Please use the code already sent")
                                    .into(),
                            );
                        } else if resend {
                            this.code_input.update(cx, |i, cx| i.clear(cx));
                            this.show_toast(
                                tr("验证码已重新发送，请查收", "Verification code resent"),
                                cx,
                            );
                        } else {
                            this.show_toast(
                                tr("验证码已发送，请查收", "Verification code sent"),
                                cx,
                            );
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
        self.login_attempt_epoch = self.login_attempt_epoch.wrapping_add(1);
        self.set_busy_message(None, cx);
        self.cancel_qr_session();
        self.clear_sensitive_inputs(cx);
        self.confirm.clear();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use crate::application_api::{
        AppResult, AppSnapshot, LoginError, QrLoginTestDriver, QrTestWaitDecision,
    };
    use crate::gpui_app::store::test_support::TestBackend;
    use gpui::{px, size, TestAppContext};

    fn fixture_png_bytes() -> Arc<[u8]> {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::new(4, 4));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("encode fixture png");
        Arc::from(buf)
    }

    fn fixture_challenge() -> QrCodeChallenge {
        QrCodeChallenge {
            image_bytes: fixture_png_bytes(),
            image_format: QrImageFormat::Png,
            expires_in: Duration::from_secs(120),
        }
    }

    enum WaitBehavior {
        /// 一直等待直至外部取消信号到达。
        PendingUntilCancel,
        /// 立即返回指定结果。
        Immediate(AppResult<QrTestWaitDecision>),
    }

    struct ScriptedAttempt {
        start: AppResult<QrCodeChallenge>,
        wait: WaitBehavior,
    }

    struct ScriptedQrDriver {
        start_count: AtomicUsize,
        attempts: Mutex<VecDeque<ScriptedAttempt>>,
        wait_behaviors: Mutex<VecDeque<WaitBehavior>>,
    }

    impl ScriptedQrDriver {
        fn with_attempts(attempts: Vec<ScriptedAttempt>) -> Arc<Self> {
            Arc::new(Self {
                start_count: AtomicUsize::new(0),
                attempts: Mutex::new(attempts.into()),
                wait_behaviors: Mutex::new(VecDeque::new()),
            })
        }

        fn pending() -> Arc<Self> {
            Self::with_attempts(Vec::new())
        }

        fn start_count(&self) -> usize {
            self.start_count.load(Ordering::SeqCst)
        }
    }

    impl QrLoginTestDriver for ScriptedQrDriver {
        fn start(
            &self,
            _device_id: &str,
        ) -> Pin<Box<dyn Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>> {
            self.start_count.fetch_add(1, Ordering::SeqCst);
            let attempt = self
                .attempts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ScriptedAttempt {
                    start: Ok(fixture_challenge()),
                    wait: WaitBehavior::PendingUntilCancel,
                });
            if attempt.start.is_ok() {
                self.wait_behaviors.lock().unwrap().push_back(attempt.wait);
            }
            let result = attempt.start;
            Box::pin(async move { result })
        }

        fn wait(
            &self,
            mut cancel_rx: tokio::sync::watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>> {
            let behavior = self
                .wait_behaviors
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(WaitBehavior::PendingUntilCancel);
            match behavior {
                WaitBehavior::Immediate(result) => Box::pin(async move { result }),
                WaitBehavior::PendingUntilCancel => Box::pin(async move {
                    if *cancel_rx.borrow() {
                        return Ok(QrTestWaitDecision::Cancelled);
                    }
                    let _ = cancel_rx.changed().await;
                    Ok(QrTestWaitDecision::Cancelled)
                }),
            }
        }
    }

    /// 带取消计数器的测试驱动，用于精确断言在途扫码轮询被及时中止。
    struct TrackingQrDriver {
        start_count: Arc<AtomicUsize>,
        cancel_count: Arc<AtomicUsize>,
    }

    impl TrackingQrDriver {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                start_count: Arc::new(AtomicUsize::new(0)),
                cancel_count: Arc::new(AtomicUsize::new(0)),
            })
        }

        fn start_count(&self) -> usize {
            self.start_count.load(Ordering::SeqCst)
        }

        fn cancel_count(&self) -> usize {
            self.cancel_count.load(Ordering::SeqCst)
        }
    }

    impl QrLoginTestDriver for TrackingQrDriver {
        fn start(
            &self,
            _device_id: &str,
        ) -> Pin<Box<dyn Future<Output = AppResult<QrCodeChallenge>> + Send + 'static>> {
            self.start_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(fixture_challenge()) })
        }

        fn wait(
            &self,
            mut cancel_rx: tokio::sync::watch::Receiver<bool>,
        ) -> Pin<Box<dyn Future<Output = AppResult<QrTestWaitDecision>> + Send + 'static>> {
            let cancel_count = self.cancel_count.clone();
            Box::pin(async move {
                if (*cancel_rx.borrow() || cancel_rx.changed().await.is_ok()) && *cancel_rx.borrow()
                {
                    cancel_count.fetch_add(1, Ordering::SeqCst);
                }
                Ok(QrTestWaitDecision::Cancelled)
            })
        }
    }

    #[gpui::test]
    fn default_opens_in_qr_mode_without_loading_saved_credentials(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver.clone());

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        cx.run_until_parked();

        view.read_with(cx, |login, _| {
            assert_eq!(login.login_mode, LoginMode::Qr);
            assert!(matches!(login.qr_state, QrUiState::Ready { .. }));
        });
        assert_eq!(driver.start_count(), 1);
        assert_eq!(backend.client.account().saved_credentials_load_count(), 0);
    }

    #[gpui::test]
    fn switching_mode_cancels_qr_loads_saved_credentials_once_and_restarts_qr(
        cx: &mut TestAppContext,
    ) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver.clone());

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        cx.run_until_parked();
        assert_eq!(driver.start_count(), 1);
        assert_eq!(driver.cancel_count(), 0);
        assert_eq!(backend.client.account().saved_credentials_load_count(), 0);

        // 切至密码登录：立即取消扫码轮询，并懒加载一次密钥环凭据。
        view.update(cx, |login, cx| {
            login.switch_login_mode(LoginMode::Password, cx);
        });
        cx.run_until_parked();
        assert_eq!(driver.cancel_count(), 1);
        assert_eq!(backend.client.account().saved_credentials_load_count(), 1);

        // 切回扫码登录：开启新一轮扫码会话。
        let switch = cx.debug_bounds("login-mode-qr").expect("扫码登录入口");
        cx.simulate_click(switch.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(driver.start_count(), 2);
        view.read_with(cx, |login, _| {
            assert_eq!(login.login_mode, LoginMode::Qr);
            assert!(matches!(login.qr_state, QrUiState::Ready { .. }));
        });

        // 再次切回密码登录：取消第二轮扫码，但不重复触发密钥环读取。
        view.update(cx, |login, cx| {
            login.switch_login_mode(LoginMode::Password, cx);
        });
        cx.run_until_parked();
        assert_eq!(driver.cancel_count(), 2);
        assert_eq!(backend.client.account().saved_credentials_load_count(), 1);
    }

    #[gpui::test]
    fn deactivate_and_window_hidden_cancel_active_qr_polling(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver.clone());

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        cx.run_until_parked();
        assert_eq!(driver.start_count(), 1);

        // 窗口隐藏时立即取消在途扫码轮询。
        view.update(cx, |login, cx| {
            login.on_window_hidden(cx);
        });
        cx.run_until_parked();
        assert_eq!(driver.cancel_count(), 1);
        view.read_with(cx, |login, _| assert!(login.qr_session.is_none()));

        // 窗口重新显示后恢复扫码轮询。
        view.update(cx, |login, cx| {
            login.on_window_shown(cx);
        });
        cx.run_until_parked();
        assert_eq!(driver.start_count(), 2);

        // 离开登录页（如 Esc / CloseLogin）立即取消在途扫码轮询。
        view.update(cx, |login, cx| {
            login.on_deactivate(cx);
        });
        cx.run_until_parked();
        assert_eq!(driver.cancel_count(), 2);
        view.read_with(cx, |login, _| {
            assert!(!login.active);
            assert!(login.qr_session.is_none());
        });
    }

    #[gpui::test]
    fn expired_and_failed_qr_states_recover_on_refresh_click(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = ScriptedQrDriver::with_attempts(vec![
            ScriptedAttempt {
                start: Ok(fixture_challenge()),
                wait: WaitBehavior::Immediate(Ok(QrTestWaitDecision::Expired)),
            },
            ScriptedAttempt {
                start: Err(AppError::Login(LoginError::NetworkUnavailable)),
                wait: WaitBehavior::PendingUntilCancel,
            },
            ScriptedAttempt {
                start: Ok(fixture_challenge()),
                wait: WaitBehavior::PendingUntilCancel,
            },
        ]);
        backend.client.account().set_qr_test_driver(driver.clone());

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).0);
        cx.run_until_parked();

        // 第一次过期后应展示遮罩刷新按钮。
        let card = cx.debug_bounds("login-qr-card").unwrap();
        view.read_with(cx, |login, _| {
            assert!(matches!(login.qr_state, QrUiState::Expired { .. }));
        });
        let refresh_btn = cx
            .debug_bounds("qr-overlay-refresh-btn")
            .expect("过期态应渲染刷新按钮");
        cx.simulate_click(refresh_btn.center(), Default::default());
        cx.run_until_parked();

        // 第二次网络失败后仍可通过遮罩刷新按钮重试。
        assert_eq!(cx.debug_bounds("login-qr-card").unwrap(), card);
        view.read_with(cx, |login, _| {
            assert!(matches!(login.qr_state, QrUiState::Failed { .. }));
        });
        let refresh_btn = cx
            .debug_bounds("qr-overlay-refresh-btn")
            .expect("失败态应渲染刷新按钮");
        cx.simulate_click(refresh_btn.center(), Default::default());
        cx.run_until_parked();

        // 第三次成功恢复至 Ready 状态。
        assert_eq!(driver.start_count(), 3);
        assert_eq!(cx.debug_bounds("login-qr-card").unwrap(), card);
        view.read_with(cx, |login, _| {
            assert!(matches!(login.qr_state, QrUiState::Ready { .. }));
        });
    }

    #[gpui::test]
    fn qr_login_layout_fits_within_default_and_minimum_window_bounds(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = ScriptedQrDriver::pending();
        backend.client.account().set_qr_test_driver(driver);

        let (_view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        let (initial, minimum) = crate::gpui_app::workspace_window_sizes(false);
        assert!(initial.width < initial.height && minimum.width < minimum.height);

        for outer in [initial, minimum] {
            let win_size = outer - size(px(2.0), px(2.0));
            cx.simulate_resize(win_size);
            cx.run_until_parked();
            let qr_card = cx.debug_bounds("login-qr-card").expect("扫码卡片应已布局");
            let refresh = cx.debug_bounds("qr-refresh-btn").expect("可刷新二维码");
            let switch = cx
                .debug_bounds("login-mode-password")
                .expect("密码登录入口应已布局");
            assert!(
                qr_card.left() >= px(0.0) && qr_card.right() <= win_size.width,
                "二维码卡片水平越界：{qr_card:?} vs {win_size:?}"
            );
            assert!(
                qr_card.bottom() < refresh.top()
                    && refresh.bottom() < switch.top()
                    && switch.bottom() <= win_size.height,
                "二维码、刷新操作和底部登录方式入口不应重叠：{qr_card:?} {refresh:?} {switch:?}"
            );
            assert!(
                switch.left() >= px(0.0)
                    && switch.right() <= win_size.width
                    && switch.top() >= px(0.0),
                "登录方式入口越界或被裁剪：{switch:?} vs {win_size:?}"
            );
        }
    }

    #[gpui::test]
    fn busy_blocks_mode_switch_and_stale_login_attempt_is_discarded(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver.clone());
        // 关闭后端执行器，确保密码登录请求立即返回 Cancelled 而不会发起真实网络请求。
        backend.client.system().shutdown();

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.active = true;
            login.login_mode = LoginMode::Password;
            login.saved_credentials = SavedCredentialsState::Consumed;
            login
        });

        view.update(cx, |login, cx| {
            login
                .account_input
                .update(cx, |i, cx| i.set_text("fixture-account", cx));
            login
                .password_input
                .update(cx, |i, cx| i.set_text("fixture-password", cx));
            login.submit_login_step(cx);
            assert!(login.busy_message(cx).is_some());

            // 忙碌态下切换回扫码模式必须被拦截。
            login.switch_login_mode(LoginMode::Qr, cx);
            assert_eq!(login.login_mode, LoginMode::Password);

            // 模拟新一次尝试或重置推进了代次，旧异步回调返回后必须被丢弃且不得清空新忙碌态。
            login.login_attempt_epoch = login.login_attempt_epoch.wrapping_add(1);
            login.set_busy_message(Some("新登录请求进行中…".into()), cx);
        });
        cx.run_until_parked();

        view.update(cx, |login, cx| {
            assert!(
                login.login_error.is_none(),
                "过期的登录尝试结果不应回写错误信息"
            );
            assert_eq!(
                login.busy_message(cx).as_deref(),
                Some("新登录请求进行中…"),
                "过期的登录尝试回调不应清除新一轮请求的忙碌提示"
            );
        });
        assert_eq!(driver.start_count(), 0);
    }

    #[gpui::test]
    fn saved_credentials_pending_fill_applies_on_switch_back_without_second_load(
        cx: &mut TestAppContext,
    ) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver);

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.on_activate(cx);
            login
        });
        cx.run_until_parked();

        // 切至密码登录发起异步读取后立刻切回扫码，返回结果应暂存为 LoadedPendingFill。
        view.update(cx, |login, cx| {
            login.switch_login_mode(LoginMode::Password, cx);
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::Loading
            ));
            login.switch_login_mode(LoginMode::Qr, cx);
        });
        cx.run_until_parked();
        assert_eq!(backend.client.account().saved_credentials_load_count(), 1);
        view.read_with(cx, |login, _| {
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::LoadedPendingFill { .. }
            ));
        });

        // 构造待回填的已保存凭据并再次切回密码模式：应直接回填且不触发第二次密钥环查询。
        view.update(cx, |login, cx| {
            login.remember_password = true;
            login
                .account_input
                .update(cx, |i, cx| i.set_text("fixture-account", cx));
            login.password_input.update(cx, |i, cx| i.clear(cx));
            login.saved_credentials = SavedCredentialsState::LoadedPendingFill {
                account: "fixture-account".into(),
                password: "fixture-secret".into(),
                remember: true,
            };
            login.switch_login_mode(LoginMode::Password, cx);
        });
        cx.run_until_parked();

        assert_eq!(backend.client.account().saved_credentials_load_count(), 1);
        view.read_with(cx, |login, cx| {
            assert_eq!(login.password_input.read(cx).text(), "fixture-secret");
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::Consumed
            ));
        });
    }

    #[gpui::test]
    fn deactivate_and_uncheck_remember_clear_cached_saved_password(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        // 只验证视图立即释放缓存，持久化请求由关闭的测试后端取消。
        backend.client.system().shutdown();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver);

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.active = true;
            login.login_mode = LoginMode::Password;
            login.remember_password = true;
            login.saved_credentials = SavedCredentialsState::LoadedPendingFill {
                account: "fixture-account".into(),
                password: "fixture-secret".into(),
                remember: true,
            };
            login
        });
        cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).0);
        cx.run_until_parked();

        // 取消勾选“记住密码”应立即释放内存中的待回填密码缓存。
        let remember_row = cx
            .debug_bounds("remember-password-row")
            .expect("记住密码复选行");
        cx.simulate_click(remember_row.center(), Default::default());
        cx.run_until_parked();
        view.read_with(cx, |login, _| {
            assert!(!login.remember_password);
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::Unloaded
            ));
        });

        // 离开登录页同样必须立即释放内存中的待回填密码缓存。
        view.update(cx, |login, cx| {
            login.saved_credentials = SavedCredentialsState::LoadedPendingFill {
                account: "fixture-account".into(),
                password: "fixture-secret".into(),
                remember: true,
            };
            login.on_deactivate(cx);
        });
        view.read_with(cx, |login, _| {
            assert!(!login.active);
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::Unloaded
            ));
        });
    }

    #[gpui::test]
    fn deactivate_clears_sensitive_inputs_and_restores_password_mask(cx: &mut TestAppContext) {
        let backend = TestBackend::new();
        let driver = TrackingQrDriver::new();
        backend.client.account().set_qr_test_driver(driver);

        let (view, cx) = cx.add_window_view(|_, cx| {
            let services = ViewServices::with_snapshot(
                backend.client.clone(),
                AppSnapshot {
                    logged_in: false,
                    ..Default::default()
                },
                cx,
            );
            let mut login = LoginView::new(services, cx);
            login.active = true;
            login.login_mode = LoginMode::Password;
            login.password_input.update(cx, |input, cx| {
                input.set_text("fixture-password", cx);
                input.toggle_obscure(cx);
            });
            login
                .code_input
                .update(cx, |input, cx| input.set_text("123456", cx));
            login
        });

        view.read_with(cx, |login, cx| {
            assert_eq!(login.password_input.read(cx).text(), "fixture-password");
            assert_eq!(login.code_input.read(cx).text(), "123456");
            assert!(!login.password_input.read(cx).is_obscured());
        });

        // 模拟账号事件先于登录 RPC 回调到达导致登录页失活：必须清空密码与验证码并恢复遮罩。
        view.update(cx, |login, cx| {
            login.on_deactivate(cx);
        });

        view.read_with(cx, |login, cx| {
            assert!(!login.active);
            assert!(login.password_input.read(cx).text().is_empty());
            assert!(login.code_input.read(cx).text().is_empty());
            assert!(
                login.password_input.read(cx).is_obscured(),
                "失活后必须恢复密码遮罩，避免下次自动填充直接显示明文"
            );
            assert!(matches!(
                login.saved_credentials,
                SavedCredentialsState::Unloaded
            ));
        });
    }
}
