//! 使用隔离后端和真实输入控件验证紧凑登录窗，不启动扫码轮询或读取凭据。

use super::*;
use crate::application_api::AppSnapshot;
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{point, px, size, Focusable, TestAppContext, VisualTestContext};

fn login_window<'a>(
    cx: &'a mut TestAppContext,
    backend: &TestBackend,
) -> (Entity<LoginView>, &'a mut VisualTestContext) {
    cx.add_window_view(|_, cx| {
        let services =
            ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
        let mut login = LoginView::new(services, cx);
        login.saved_credentials = SavedCredentialsState::Consumed;
        login
    })
}

#[gpui::test]
fn switching_modes_and_showing_errors_preserves_login_controls(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = login_window(cx, &backend);
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(false);
    for bounds in [initial, minimum] {
        // 主工作台边框在四边各占一个逻辑像素。
        let inner = bounds - size(px(2.0), px(2.0));
        cx.simulate_resize(inner);
        view.update(cx, |view, cx| {
            view.login_mode = LoginMode::Qr;
            cx.notify();
        });
        cx.run_until_parked();
        let switch_pwd = cx.debug_bounds("login-mode-password").unwrap();
        assert!(cx.debug_bounds("login-mode-qr").is_none());
        assert!(
            cx.debug_bounds("login-heading").is_none(),
            "登录窗顶栏不应渲染标题或图标"
        );
        let header = cx.debug_bounds("login-header").unwrap();
        let qr = cx.debug_bounds("login-qr-card").unwrap();
        assert_eq!(
            header.center().y,
            inner.height - switch_pwd.center().y,
            "顶栏与底栏切换入口应相对窗口上下等距对称"
        );
        assert!(qr.top() > header.bottom());
        assert!((qr.center().x - inner.width * 0.5).abs() <= px(1.0));
        assert_eq!(qr.size.width, qr.size.height);
        assert!(qr.bottom() < switch_pwd.top() && switch_pwd.bottom() <= inner.height);

        cx.simulate_click(switch_pwd.center(), Default::default());
        cx.run_until_parked();
        // 切换登录方式时，顶栏保持留白且底部入口位置不变。
        assert!(cx.debug_bounds("login-heading").is_none());
        let switch_qr = cx.debug_bounds("login-mode-qr").unwrap();
        assert!(cx.debug_bounds("login-mode-password").is_none());
        assert_eq!(switch_qr.center().y, switch_pwd.center().y);

        let form_title = cx.debug_bounds("login-form-title").unwrap();
        let account = cx.debug_bounds("login-account").unwrap();
        let password = cx.debug_bounds("login-password").unwrap();
        let submit = cx.debug_bounds("login-submit-btn").unwrap();
        assert!(qr.size.width < account.size.width);
        assert!(header.bottom() < form_title.top() && form_title.bottom() < account.top());
        assert!((form_title.center().x - account.center().x).abs() <= px(1.0));
        assert!(submit.bottom() < switch_qr.top());
        assert!(account.bottom() < password.top());
        assert!(password.bottom() < submit.top());
        assert_eq!(account.left(), submit.left());
        assert_eq!(account.right(), submit.right());
        assert_eq!(account.size.height, px(40.0));
        assert_eq!(account.size.height, submit.size.height);
        assert_eq!(
            cx.debug_bounds("remember-password-row").unwrap().left(),
            account.left()
        );

        // 账号框清空按钮仅在存在文本时出现，点击后清空并自动隐藏。
        assert!(cx.debug_bounds("login-account-clear-btn").is_none());
        view.update(cx, |view, cx| {
            view.account_input
                .update(cx, |input, cx| input.set_text("13800138000", cx));
        });
        cx.run_until_parked();
        let clear_btn = cx
            .debug_bounds("login-account-clear-btn")
            .expect("非空账号框应显示清空按钮");
        cx.simulate_click(clear_btn.center(), Default::default());
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.account_input.read(cx).text().is_empty());
        });
        assert!(cx.debug_bounds("login-account-clear-btn").is_none());

        cx.simulate_click(submit.center(), Default::default());
        cx.run_until_parked();
        let error = cx.debug_bounds("login-error").unwrap();
        assert!(submit.bottom() < error.top() && error.bottom() < switch_qr.top());
        assert_eq!(cx.debug_bounds("login-submit-btn").unwrap(), submit);
        assert_eq!(cx.debug_bounds("login-mode-qr").unwrap(), switch_qr);

        view.update(cx, |view, cx| {
            view.login_error = Some("无法连接小米账号服务\n请检查网络后重试".into());
            cx.notify();
        });
        cx.run_until_parked();
        let multiline = cx.debug_bounds("login-error").unwrap();
        assert!(multiline.size.height > error.size.height);
        assert_eq!(multiline.left(), submit.left());
        assert_eq!(multiline.right(), submit.right());
        assert!(multiline.bottom() < switch_qr.top());
        assert_eq!(cx.debug_bounds("login-submit-btn").unwrap(), submit);

        view.update(cx, |view, cx| {
            view.login_stage = LoginStage::EnterCode(VerifyChannel::Email);
            view.resend_cooldown_secs = 60;
            view.login_error = Some("验证码错误或已过期，请核对后重试".into());
            cx.notify();
        });
        cx.run_until_parked();
        let back = cx.debug_bounds("login-back").unwrap();
        let code_title = cx.debug_bounds("login-form-title").unwrap();
        assert!(cx.debug_bounds("login-mode-qr").is_none());
        assert!(cx.debug_bounds("login-mode-password").is_none());
        assert!(back.bottom() <= inner.height);
        assert!(code_title.bottom() < cx.debug_bounds("login-code").unwrap().top());
        assert!(cx.debug_bounds("login-code").unwrap().bottom() < back.top());
        assert!(cx.debug_bounds("login-error").unwrap().bottom() < back.top());
        cx.simulate_click(back.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("login-account").unwrap(), account);
        assert!(cx.debug_bounds("login-error").is_none());
        assert_eq!(cx.debug_bounds("login-mode-qr").unwrap(), switch_qr);
    }
}

#[gpui::test]
fn field_padding_focuses_inputs_and_tab_follows_the_visible_form(cx: &mut TestAppContext) {
    cx.update(crate::gpui_app::components::focus::bind_keys);
    let backend = TestBackend::new();
    let (view, cx) = login_window(cx, &backend);
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).1);
    cx.run_until_parked();
    let switch = cx.debug_bounds("login-mode-password").unwrap();
    cx.simulate_click(switch.center(), Default::default());
    cx.run_until_parked();
    let (account, password, code, submit, mode_switch) = view.read_with(cx, |view, cx| {
        (
            view.account_input.read(cx).focus_handle(cx),
            view.password_input.read(cx).focus_handle(cx),
            view.code_input.read(cx).focus_handle(cx),
            view.submit_focus.clone(),
            view.mode_switch_focus.clone(),
        )
    });
    let field = cx.debug_bounds("login-account").unwrap();
    let padding = point(field.left() + px(8.0), field.center().y);
    cx.simulate_click(padding, Default::default());
    cx.update(|window, _| assert!(account.is_focused(window)));
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(password.is_focused(window)));
    cx.simulate_keystrokes("shift-tab");
    cx.update(|window, _| assert!(account.is_focused(window)));
    let eye = cx.debug_bounds("toggle-pwd-eye-btn").unwrap();
    cx.simulate_click(eye.center(), Default::default());
    view.update(cx, |view, cx| {
        assert!(!view.password_input.read(cx).is_obscured());
        view.login_stage = LoginStage::EnterCode(VerifyChannel::Sms);
        cx.notify();
    });
    cx.run_until_parked();
    let field = cx.debug_bounds("login-code").unwrap();
    cx.simulate_click(field.center(), Default::default());
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(submit.is_focused(window)));
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(mode_switch.is_focused(window)));
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(code.is_focused(window)));
}

#[gpui::test]
fn busy_login_blocks_secondary_mode_switch_and_back_button(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = login_window(cx, &backend);
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).0);
    view.update(cx, |view, cx| {
        view.login_mode = LoginMode::Password;
        view.set_busy_message(Some("正在连接小米账号服务…".into()), cx);
        cx.notify();
    });
    cx.run_until_parked();

    let scan_btn = cx.debug_bounds("login-mode-qr").expect("扫码按钮");
    cx.simulate_click(scan_btn.center(), Default::default());
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.login_mode, LoginMode::Password);
    });

    view.update(cx, |view, cx| {
        view.login_stage = LoginStage::EnterCode(VerifyChannel::Sms);
        view.login_error = Some("请稍候".into());
        cx.notify();
    });
    cx.run_until_parked();
    let back_btn = cx.debug_bounds("login-back").expect("返回按钮");
    cx.simulate_click(back_btn.center(), Default::default());
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.login_stage, LoginStage::EnterCode(VerifyChannel::Sms));
    });

    // 返回后，旧验证码请求的异步回调不应再影响当前表单。
    let epoch_before = view.read_with(cx, |view, _| view.login_attempt_epoch);
    view.update(cx, |view, cx| {
        view.set_busy_message(None, cx);
        cx.notify();
    });
    cx.run_until_parked();
    let back_btn = cx.debug_bounds("login-back").expect("返回按钮");
    cx.simulate_click(back_btn.center(), Default::default());
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.login_attempt_epoch, epoch_before + 1);
        assert_eq!(view.login_stage, LoginStage::Credentials);
        assert!(view.login_error.is_none());
    });
}

#[gpui::test]
fn qr_image_bleeds_past_clip_to_avoid_atlas_edge_artifacts(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (view, cx) = login_window(cx, &backend);
    let img = image::DynamicImage::ImageRgba8(image::RgbaImage::new(4, 4));
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode fixture png");
    let qr_image = Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, buf));

    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).0);
    view.update(cx, |view, cx| {
        view.login_mode = LoginMode::Qr;
        view.qr_state = QrUiState::Ready { image: qr_image };
        cx.notify();
    });
    cx.run_until_parked();

    let card = cx.debug_bounds("login-qr-card").expect("二维码卡片");
    let clip = cx.debug_bounds("login-qr-clip").expect("二维码裁剪容器");
    let image = cx.debug_bounds("login-qr-image").expect("二维码图片容器");
    let refresh = cx.debug_bounds("qr-refresh-btn").expect("可刷新二维码");
    assert!(card.bottom() < refresh.top());
    assert!(clip.left() >= card.left() && clip.right() <= card.right());
    assert!(clip.top() >= card.top() && clip.bottom() <= card.bottom());
    assert_eq!(image.left(), clip.left() - px(1.0));
    assert_eq!(image.right(), clip.right() + px(1.0));
    assert_eq!(image.top(), clip.top() - px(1.0));
    assert_eq!(image.bottom(), clip.bottom() + px(1.0));
}

#[gpui::test]
fn keyboard_tab_and_enter_switch_qr_to_password_and_toggle_remember(cx: &mut TestAppContext) {
    cx.update(crate::gpui_app::components::focus::bind_keys);
    let backend = TestBackend::new();
    let (view, cx) = login_window(cx, &backend);
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(false).1);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();

    let (root_focus, account, password, remember, mode_switch) = view.read_with(cx, |view, cx| {
        assert_eq!(view.login_mode, LoginMode::Qr);
        assert!(view.remember_password);
        (
            view.root_focus.clone(),
            view.account_input.read(cx).focus_handle(cx),
            view.password_input.read(cx).focus_handle(cx),
            view.remember_focus.clone(),
            view.mode_switch_focus.clone(),
        )
    });
    cx.update(|window, app| {
        window.focus(&root_focus, app);
    });

    // 默认扫码页：Tab 聚焦底部「密码登录」，按 Enter 切至密码登录并自动聚焦账号框。
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(mode_switch.is_focused(window)));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    view.read_with(cx, |view, _| {
        assert_eq!(view.login_mode, LoginMode::Password);
    });
    cx.update(|window, _| assert!(account.is_focused(window)));

    // 密码页：Tab 依次经过密码框与「记住密码」，按 Space 切换勾选状态。
    // 关闭后台执行器，避免取消勾选触发 forget_saved_password 在测试调度器外唤醒 Tokio 线程。
    backend.client.system().shutdown();
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(password.is_focused(window)));
    cx.simulate_keystrokes("tab");
    cx.update(|window, _| assert!(remember.is_focused(window)));

    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    view.read_with(cx, |view, _| assert!(!view.remember_password));

    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    view.read_with(cx, |view, _| assert!(view.remember_password));
}
