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

#[gpui::test]
fn cloud_peer_modal_centers_confirms_binding_and_unwinds_escape_layers(cx: &mut TestAppContext) {
    use crate::application_api::{CloudPeerOption, CloudPeerOptions, DeviceMode};

    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.update(|window, app| {
        window.focus(&workspace.read(app).focus_handle.clone(), app);
        window.activate_window();
    });
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.device_profile.mode = DeviceMode::MacBook;
        });
        root.interconnect.update(cx, |view, cx| {
            view.seed_cloud_peer_options_for_test(CloudPeerOptions {
                scope: "fixture-scope".into(),
                devices: vec![
                    CloudPeerOption {
                        key: "fixture-key-1".into(),
                        label: "Example Phone A".into(),
                        can_ring: true,
                    },
                    CloudPeerOption {
                        key: "fixture-key-2".into(),
                        label: "Example Pad B".into(),
                        can_ring: false,
                    },
                ],
                selected: Some("fixture-key-1".into()),
            });
            cx.notify();
        });
    });
    cx.run_until_parked();

    // 详情页只展示紧凑入口行，不内联展开候选设备按钮。
    assert!(cx.debug_bounds("device-cloud-peers").is_some());
    assert!(cx.debug_bounds("dev-cloud-peer-dialog").is_none());
    assert!(cx.debug_bounds("cloud-binding-0").is_none());

    click(cx, "device-cloud-peers");
    let mask = cx.debug_bounds("dev-cloud-peer-backdrop").unwrap();
    let dialog = cx.debug_bounds("dev-cloud-peer-dialog").unwrap();
    assert!(mask.size.width >= minimum.width - px(2.0));
    assert!((dialog.center() - mask.center()).magnitude() <= 1.0);
    assert!(cx.debug_bounds("dev-cloud-peer-list").is_some());
    assert!(cx.debug_bounds("cloud-binding-0").is_some());
    assert!(cx.debug_bounds("cloud-binding-1").is_some());

    // 点击「解除关联」进入二次确认态；Esc 应依次取消确认 -> 关闭弹窗 -> 返回设备列表。
    click(cx, "cloud-binding-0");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-cloud-peer-dialog").is_some());

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-cloud-peer-dialog").is_none());
    assert!(cx.debug_bounds("device-cloud-peers").is_some());

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-hub").is_some());
}
