//! 验证设备信息弹窗相对整窗居中，并隔离底层的导航、滚动与键盘事件。

use super::{detail::detail_workspace, *};

fn click(cx: &mut gpui::VisualTestContext, key: &'static str) {
    let button = cx.debug_bounds(key).unwrap();
    cx.simulate_click(button.center(), Default::default());
    cx.run_until_parked();
}

#[gpui::test]
fn backdrop_covers_the_sidebar_and_consumes_outside_clicks(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    for (size, outside) in [
        (minimum, "detail-back"),
        (gpui::size(px(1280.0), px(800.0)), "sb-clipboard"),
    ] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        click(cx, "dev-detail-toggle-info");
        let mask = cx.debug_bounds("dev-detail-info-backdrop").unwrap();
        let panel = cx.debug_bounds("dev-detail-info").unwrap();
        assert!(mask.size.width >= size.width - px(2.0));
        assert!(mask.size.height >= size.height - px(2.0));
        assert!((panel.center() - mask.center()).magnitude() <= 1.0);
        assert!(panel.top() > mask.top() && panel.bottom() < mask.bottom());
        click(cx, "dev-detail-info-fields");
        assert_eq!(cx.debug_bounds("dev-detail-info"), Some(panel));
        click(cx, outside);
        assert!(cx.debug_bounds("dev-detail-info").is_none());
        assert!(cx.debug_bounds("dev-detail-toggle-info").is_some());
    }
}

#[gpui::test]
fn long_fields_scroll_without_moving_the_dialog_or_detail(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].name = "用于换行的示例名称".repeat(120);
        });
    });
    cx.run_until_parked();
    click(cx, "dev-detail-all-apps");
    click(cx, "dev-detail-toggle-info");
    let fields = cx.debug_bounds("dev-detail-info-fields").unwrap();
    let close = cx.debug_bounds("dev-detail-info-close").unwrap();
    let apps = cx.debug_bounds("dev-detail-app-grid").unwrap();
    assert!(close.bottom() <= fields.top());
    assert!(cx.debug_bounds("dev-detail-ip").unwrap().top() > fields.bottom());
    cx.simulate_event(gpui::ScrollEvent {
        position: fields.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-5000.0))),
        ..Default::default()
    });
    cx.run_until_parked();
    let ip = cx.debug_bounds("dev-detail-ip").unwrap();
    assert!(ip.top() >= fields.top() && ip.bottom() <= fields.bottom());
    assert_eq!(cx.debug_bounds("dev-detail-info-close"), Some(close));
    assert_eq!(cx.debug_bounds("dev-detail-app-grid"), Some(apps));
}

#[gpui::test]
fn escape_closes_settings_then_device_info_then_detail(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.update(|window, app| {
        window.focus(&workspace.read(app).focus_handle.clone(), app);
        window.activate_window();
    });
    cx.run_until_parked();
    click(cx, "dev-detail-toggle-info");
    cx.dispatch_action(shortcuts::SwitchNav2);
    cx.dispatch_action(shortcuts::FocusSearch);
    assert!(cx.debug_bounds("dev-detail-info").is_some());
    cx.dispatch_action(shortcuts::SwitchSettings);
    assert!(cx.debug_bounds("settings-panel").is_some());
    assert!(cx.debug_bounds("dev-detail-info").is_none());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("dev-detail-info").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("dev-detail-info").is_none());
    assert!(cx.debug_bounds("dev-detail-toggle-info").is_some());
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("device-hub").is_some());
}

#[gpui::test]
fn removed_device_dismisses_the_dialog_even_if_it_returns(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    click(cx, "dev-detail-toggle-info");
    assert!(cx.debug_bounds("dev-detail-info").is_some());
    for id in ["example-other", "example-phone"] {
        workspace.update(cx, |root, cx| {
            root.update_snapshot(Domain::Device, cx, |snapshot| {
                snapshot.devices[0].id = id.into();
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("dev-detail-info").is_none());
        assert_eq!(
            workspace.read_with(cx, |root, _| root.route.escape_layer()),
            EscapeLayer::Page
        );
    }
    assert!(cx.debug_bounds("dev-detail-toggle-info").is_some());
}
