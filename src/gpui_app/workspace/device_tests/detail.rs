//! 设备详情的窗口适配、状态披露和操作分发。

use super::*;
use crate::application_api::RecentAppView;

const QUICK_ACTIONS: [&str; 6] = [
    "dev-detail-mirror-btn",
    "dev-detail-send-file-btn",
    "dev-detail-remote-files-btn",
    "dev-detail-hotspot-btn",
    "dev-detail-ring-btn",
    "dev-detail-unlock-btn",
];

pub(super) fn detail_workspace(
    backend: &TestBackend,
    cx: &mut Context<InterconnectWorkspace>,
) -> InterconnectWorkspace {
    let mut phone = sample_device();
    phone.name = "示例手机".repeat(42);
    phone.ssid = "ExampleNetwork".into();
    phone.ip_addresses = vec!["example-address".into()];
    phone.battery = Some(100);
    let snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        devices: vec![phone].into(),
        recent_apps: (0..10)
            .map(|index| RecentAppView {
                device_id: "example-phone".into(),
                package_name: format!("example.app{index}"),
                app_name: "示例应用".repeat(10),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
    let mut root = InterconnectWorkspace::with_services(services, cx);
    root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    root.update_snapshot(Domain::Clipboard, cx, |snapshot| {
        snapshot.history = (1..=8)
            .map(|id| {
                ClipboardItemView::from_json(&serde_json::json!({
                    "id": id,
                    "content": "用于检查剪贴板预览的示例文本".repeat(24),
                    "is_across_devices": true,
                    "source_device_id": "example-phone",
                    "source_device_name": "示例手机",
                }))
            })
            .collect::<Vec<_>>()
            .into();
        snapshot.history_more = true;
    });
    root
}

#[gpui::test]
fn app_strip_and_full_width_clipboard_fit_the_initial_viewport(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [minimum, initial, gpui::size(px(1260.0), px(720.0))] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let overview = cx.debug_bounds("dev-detail-overview").unwrap();
        let apps = cx.debug_bounds("dev-detail-recent-apps").unwrap();
        let clips = cx.debug_bounds("dev-detail-clipboard").unwrap();
        assert!(apps.bottom() < overview.bottom() && overview.bottom() <= clips.top());
        assert_eq!(clips.left(), overview.left());
        assert_eq!(clips.right(), overview.right());
        assert!(clips.bottom() < size.height && clips.right() < size.width);
        assert!(cx.debug_bounds("dev-detail-info").is_none());
        let app = cx.debug_bounds("dev-detail-app-0").unwrap();
        let last = cx.debug_bounds("dev-detail-app-3").unwrap();
        cx.simulate_mouse_move(app.center(), None, Default::default());
        cx.run_until_parked();
        let all = cx.debug_bounds("dev-detail-all-apps").unwrap();
        let refresh = cx.debug_bounds("dev-detail-query-recent-apps-btn").unwrap();
        assert!(cx.debug_bounds("dev-detail-app-4").is_none());
        assert_eq!(cx.debug_bounds("dev-detail-app-0").unwrap(), app);
        assert_eq!(app.top(), last.top());
        assert!(last.right() < refresh.left() && refresh.right() <= all.left());
        assert!(all.right() <= apps.right());
        assert_eq!(app.size, last.size);
        let clip = cx.debug_bounds("clipboard-row-1").unwrap();
        let content = cx.debug_bounds("clipboard-content-1").unwrap();
        let meta = cx.debug_bounds("clipboard-meta-1").unwrap();
        let favorite = cx.debug_bounds("clipboard-favorite-1").unwrap();
        assert_eq!(clip.size.width, clips.size.width);
        assert!(content.size.width > clip.size.width * 0.6);
        assert!(content.right() < meta.left() && meta.right() < favorite.left());
        assert!((content.center().y - meta.center().y).abs() <= px(1.0));
        let picture = cx.debug_bounds("dev-detail-picture").unwrap();
        let title = cx.debug_bounds("dev-detail-name").unwrap();
        let toggle = cx.debug_bounds("dev-detail-toggle-info").unwrap();
        let status = cx.debug_bounds("dev-detail-status").unwrap();
        let battery = cx.debug_bounds("dev-detail-battery").unwrap();
        assert!(picture.left() >= overview.left() && picture.right() < title.left());
        assert!(title.right() <= toggle.left() && toggle.right() < status.left());
        assert!(status.right() <= overview.right());
        assert!((title.center().y - toggle.center().y).abs() <= px(1.0));
        assert!((title.center().y - status.center().y).abs() <= px(1.0));
        assert!(apps.left() > picture.right() && apps.right() <= overview.right());
        assert!(battery.right() <= status.right());
        let actions = QUICK_ACTIONS.map(|key| cx.debug_bounds(key).unwrap());
        assert!(title.bottom() < actions[0].top() && actions[0].bottom() < apps.top());
        assert!(actions[0].left() > picture.right() && actions[5].right() <= overview.right());
        assert!(actions[0].top() < picture.bottom());
        for pair in actions.windows(2) {
            assert_eq!(pair[0].top(), pair[1].top());
            assert!(pair[0].right() < pair[1].left());
        }
    }
}

#[gpui::test]
fn clipboard_fits_whole_rows_to_the_window_without_leaving_a_large_bottom_gap(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    for (extra, last_row, rows) in [
        (0.0, "clipboard-row-5", 5.0),
        (80.0, "clipboard-row-6", 6.0),
        (160.0, "clipboard-row-7", 7.0),
        (210.0, "clipboard-row-8", 8.0),
    ] {
        let height = minimum.height + px(extra);
        cx.simulate_resize(gpui::size(minimum.width, height));
        cx.run_until_parked();
        let first = cx.debug_bounds("clipboard-row-1").unwrap();
        let second = cx.debug_bounds("clipboard-row-2").unwrap();
        let last = cx.debug_bounds(last_row).unwrap();
        let list = cx.debug_bounds("dev-detail-clipboard-list").unwrap();
        assert_eq!(list.size.height, first.size.height * rows);
        assert!(first.size.height < px(40.0));
        assert_eq!(second.top(), first.bottom());
        assert_eq!(first.top(), list.top());
        assert_eq!(last.bottom(), list.bottom());
        assert!((px(12.0)..=px(25.0)).contains(&(height - last.bottom())));
        assert_eq!(
            cx.debug_bounds("dev-detail-clipboard-track").is_some(),
            rows < 8.0
        );
    }
}

#[gpui::test]
fn clipboard_scrollbar_only_shows_while_hovering_rows_and_can_be_dragged(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let list = cx.debug_bounds("dev-detail-clipboard-list").unwrap();
    let header = cx.debug_bounds("dev-detail-clipboard-heading").unwrap();
    let track = cx.debug_bounds("dev-detail-clipboard-track").unwrap();
    // 隐藏的滑轨仍有布局边界，检查实际绘制的滑块。
    let thumb_visible = |window: &mut gpui::Window, _: &mut gpui::App| {
        let bounds = track.scale(window.scale_factor());
        window.painted_quads().iter().any(|quad| {
            bounds.contains(&quad.bounds.origin) && quad.bounds.right() <= bounds.right()
        })
    };
    assert!(!cx.update(thumb_visible));
    cx.simulate_mouse_move(list.center(), None, Default::default());
    cx.run_until_parked();
    assert!(cx.update(thumb_visible));
    let start = point(track.center().x, track.top() + px(3.0));
    let end = point(track.center().x, track.bottom() - px(2.0));
    cx.simulate_mouse_move(start, None, Default::default());
    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert!(cx.update(thumb_visible));
    let last = cx.debug_bounds("clipboard-row-8").unwrap();
    assert!(list.contains(&last.center()));
    cx.simulate_mouse_move(header.center(), None, Default::default());
    cx.run_until_parked();
    assert!(!cx.update(thumb_visible));
    assert_eq!(cx.debug_bounds("clipboard-row-8").unwrap(), last);
}

#[gpui::test]
fn clipboard_scroll_loads_older_device_records_without_moving_the_header(cx: &mut TestAppContext) {
    let backend = TestBackend::with_histories(true);
    let (page, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::new(backend.client.clone(), cx);
        InterconnectView::new(services, cx)
    });
    let mut size = crate::gpui_app::workspace_window_sizes(true).1;
    size.width -= px(SIDEBAR_WIDTH_PX);
    cx.simulate_resize(size);
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Device, cx, |snapshot| {
            let mut phone = sample_device();
            phone.id = "fixture-a".into();
            snapshot.devices = vec![phone].into();
        });
        page.show_detail("fixture-a".into(), cx);
    });
    cx.run_until_parked();
    let list = cx.debug_bounds("dev-detail-clipboard-list").unwrap();
    let header = cx.debug_bounds("dev-detail-clipboard-heading").unwrap();
    let title = cx.debug_bounds("dev-detail-name").unwrap();
    assert_eq!(
        page.read_with(cx, |page, cx| page.snapshot(cx).history.len()),
        8
    );
    assert!(cx.debug_bounds("clipboard-row-1").is_none());
    for delta in [-72.0, -1000.0] {
        cx.simulate_event(gpui::ScrollEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(delta))),
            ..Default::default()
        });
        cx.run_until_parked();
        assert_eq!(
            page.read_with(cx, |page, cx| page.snapshot(cx).history.len()),
            10
        );
    }
    page.update(cx, |page, cx| {
        let snapshot = page.snapshot(cx);
        assert!(!snapshot.history_more);
        assert_eq!(snapshot.history[9].content, "sample-001");
        page.refresh_now(Domain::Clipboard, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, cx| page.snapshot(cx).history.len()),
        10
    );
    assert!(list.contains(&cx.debug_bounds("clipboard-row-1").unwrap().center()));
    assert!(cx.debug_bounds("dev-detail-all-clip-btn").is_some());
    assert_eq!(
        cx.debug_bounds("dev-detail-clipboard-heading").unwrap(),
        header
    );
    assert_eq!(cx.debug_bounds("dev-detail-name").unwrap(), title);
    page.update(cx, |page, cx| {
        page.close_detail(cx);
        page.show_detail("fixture-a".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        cx.debug_bounds("clipboard-row-10").unwrap().top(),
        list.top()
    );
}

#[gpui::test]
fn recent_apps_sync_on_entry_and_reconnection_only(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    page.update(cx, |page, cx| {
        page.show_detail("example-phone".into(), cx);
        page.close_detail(cx);
        page.show_detail("example-phone".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(backend.recent_app_queries(), ["example-phone"]);
    assert!(page
        .read_with(cx, |page, cx| page.feedback.read(cx).message())
        .is_none());
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].battery = Some(77);
        });
    });
    cx.run_until_parked();
    assert_eq!(backend.recent_app_queries().len(), 1);
    for transport in ["ble", "wlan"] {
        page.update(cx, |page, cx| {
            page.update_snapshot(Domain::Device, cx, |snapshot| {
                snapshot.devices[0].transport = transport.into();
            });
        });
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("dev-detail-query-recent-apps-btn")
                .is_some(),
            transport == "wlan"
        );
    }
    assert_eq!(backend.recent_app_queries().len(), 2);
    let refresh = cx.debug_bounds("dev-detail-query-recent-apps-btn").unwrap();
    cx.simulate_click(refresh.center(), Default::default());
    cx.run_until_parked();
    assert_eq!(backend.recent_app_queries().len(), 3);
    assert!(page
        .read_with(cx, |page, cx| page.feedback.read(cx).message())
        .is_some());
    page.update(cx, |page, cx| {
        page.close_detail(cx);
        page.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.mirror_relay_enabled = false;
        });
        page.show_detail("example-phone".into(), cx);
    });
    cx.run_until_parked();
    assert_eq!(backend.recent_app_queries().len(), 3);
}

#[gpui::test]
fn cached_apps_and_pending_queries_do_not_block_other_devices(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    page.update(cx, |page, cx| {
        page.update_snapshot(Domain::Device, cx, |snapshot| {
            let mut second = sample_device();
            second.id = "example-second".into();
            snapshot.devices = vec![sample_device(), second].into();
        });
        page.update_snapshot(Domain::Mirror, cx, |snapshot| {
            snapshot.recent_apps = vec![RecentAppView {
                device_id: "example-phone".into(),
                app_name: "示例应用".into(),
                package_name: "example.app".into(),
                ..Default::default()
            }];
        });
        page.show_detail("example-phone".into(), cx);
        page.close_detail(cx);
        page.show_detail("example-second".into(), cx);
    });
    cx.run_until_parked();
    let mut queries = backend.recent_app_queries();
    queries.sort();
    assert_eq!(queries, ["example-phone", "example-second"]);
    assert!(cx.debug_bounds("dev-detail-app-0").is_none());
    assert!(page
        .read_with(cx, |page, cx| page.feedback.read(cx).message())
        .is_none());
}

#[gpui::test]
fn active_operations_keep_the_same_button_positions(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let before = QUICK_ACTIONS.map(|key| cx.debug_bounds(key).unwrap());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| {
            let target = snapshot.devices[0].id.clone();
            snapshot.mirror_devices = vec![target.clone()];
            snapshot.ringfind_operations = vec![RingOperation {
                target: target.clone(),
                operation_id: 1,
                start: true,
                phase: RingPhase::Ringing,
            }];
            snapshot.hotspot_devices = vec![HotspotDeviceView {
                device_id: target,
                phase: "Active".into(),
                ..Default::default()
            }];
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-hotspot-card").is_some());
    assert_eq!(
        QUICK_ACTIONS.map(|key| cx.debug_bounds(key).unwrap()),
        before
    );
}

#[gpui::test]
fn collapsing_apps_and_empty_states_restore_the_clipboard_layout(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    let picture = cx.debug_bounds("dev-detail-picture").unwrap();
    let clips = cx.debug_bounds("dev-detail-clipboard").unwrap();
    assert!(clips.bottom() < minimum.height);
    assert!(picture.top() > cx.debug_bounds("detail-header").unwrap().bottom());
    let mut bottom = clips.top();
    for key in [
        "clipboard-row-1",
        "clipboard-row-2",
        "clipboard-row-3",
        "clipboard-row-4",
        "clipboard-row-5",
    ] {
        let row = cx.debug_bounds(key).unwrap();
        assert!(row.top() >= bottom && row.bottom() <= clips.bottom());
        bottom = row.bottom();
    }
    let all = cx.debug_bounds("dev-detail-all-apps").unwrap();
    let actions = QUICK_ACTIONS.map(|key| cx.debug_bounds(key).unwrap());
    cx.simulate_click(all.center(), Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("dev-detail-picture").unwrap(), picture);
    assert_eq!(
        QUICK_ACTIONS.map(|key| cx.debug_bounds(key).unwrap()),
        actions
    );
    assert_eq!(cx.debug_bounds("dev-detail-all-apps").unwrap(), all);
    let grid = cx.debug_bounds("dev-detail-app-grid").unwrap();
    assert!(grid.top() >= all.bottom());
    assert!(grid.bottom() < cx.debug_bounds("dev-detail-clipboard").unwrap().top());
    for key in [
        "dev-detail-app-0",
        "dev-detail-app-1",
        "dev-detail-app-2",
        "dev-detail-app-3",
        "dev-detail-app-4",
        "dev-detail-app-5",
        "dev-detail-app-6",
        "dev-detail-app-7",
        "dev-detail-app-8",
        "dev-detail-app-9",
    ] {
        let app = cx.debug_bounds(key).unwrap();
        assert!(app.left() >= grid.left() && app.right() <= grid.right());
        assert!(app.top() >= grid.top() && app.bottom() <= grid.bottom());
    }
    cx.simulate_click(all.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-app-grid").is_none());
    assert!(cx.debug_bounds("dev-detail-app-3").is_some());
    assert!(cx.debug_bounds("dev-detail-app-4").is_none());
    assert_eq!(cx.debug_bounds("dev-detail-clipboard").unwrap(), clips);
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| snapshot.recent_apps.clear());
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-app-0").is_none());
    assert_eq!(cx.debug_bounds("dev-detail-clipboard").unwrap(), clips);
    let load = cx.debug_bounds("dev-detail-query-recent-apps-btn").unwrap();
    assert!(load.bottom() < clips.top());
    assert!(cx.debug_bounds("dev-detail-all-apps").is_none());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            snapshot.history = Vec::new().into();
            snapshot.history_more = false;
        });
    });
    cx.run_until_parked();
    assert_eq!(
        cx.debug_bounds("dev-detail-query-recent-apps-btn").unwrap(),
        load
    );
    assert!(cx.debug_bounds("dev-detail-all-clip-btn").is_none());
    assert!(cx.debug_bounds("clipboard-row-1").is_none());
    assert_eq!(
        cx.debug_bounds("dev-detail-clipboard").unwrap().left(),
        clips.left()
    );
    assert_eq!(cx.debug_bounds("dev-detail-picture").unwrap(), picture);
}

#[gpui::test]
fn recent_apps_wrap_in_three_columns_and_collapse_when_the_list_shrinks(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| {
            snapshot.recent_apps = (0..29)
                .map(|index| RecentAppView {
                    device_id: "example-phone".into(),
                    package_name: format!("example.app{index}"),
                    app_name: format!("示例应用{index}"),
                    ..Default::default()
                })
                .collect();
        });
    });
    cx.run_until_parked();
    let overview = cx.debug_bounds("dev-detail-overview").unwrap();
    let apps = cx.debug_bounds("dev-detail-recent-apps").unwrap();
    let clipboard = cx.debug_bounds("dev-detail-clipboard-list").unwrap();
    assert!(apps.right() <= overview.right());
    let all = cx.debug_bounds("dev-detail-all-apps").unwrap();
    cx.simulate_click(all.center(), Default::default());
    cx.run_until_parked();
    let first = cx.debug_bounds("dev-detail-app-0").unwrap();
    let third = cx.debug_bounds("dev-detail-app-2").unwrap();
    let fourth = cx.debug_bounds("dev-detail-app-3").unwrap();
    let last = cx.debug_bounds("dev-detail-app-28").unwrap();
    assert_eq!(first.top(), third.top());
    assert_eq!(first.left(), fourth.left());
    assert!(third.bottom() <= fourth.top() && fourth.bottom() < last.top());
    assert!(last.bottom() <= cx.debug_bounds("dev-detail-app-grid").unwrap().bottom());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| {
            snapshot.recent_apps.truncate(3)
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-app-2").is_some());
    assert!(cx.debug_bounds("dev-detail-app-3").is_none());
    assert!(cx.debug_bounds("dev-detail-all-apps").is_none());
    assert!(cx.debug_bounds("dev-detail-app-grid").is_none());
    assert_eq!(cx.debug_bounds("dev-detail-recent-apps").unwrap(), apps);
    assert_eq!(
        cx.debug_bounds("dev-detail-clipboard-list").unwrap(),
        clipboard
    );
}

#[gpui::test]
fn device_info_preserves_expanded_apps_and_clipboard_layout(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].name = "示例手机".into();
        });
    });
    cx.run_until_parked();
    let all = cx.debug_bounds("dev-detail-all-apps").unwrap();
    let info = cx.debug_bounds("dev-detail-toggle-info").unwrap();
    let name = cx.debug_bounds("dev-detail-name").unwrap();
    let status = cx.debug_bounds("dev-detail-status").unwrap();
    assert_eq!(info.left(), name.right());
    assert!(status.left() - info.right() > info.size.width);
    cx.simulate_click(all.center(), Default::default());
    cx.run_until_parked();
    let grid = cx.debug_bounds("dev-detail-app-grid").unwrap();
    let clips = cx.debug_bounds("dev-detail-clipboard").unwrap();
    for (key, open) in [
        ("dev-detail-toggle-info", true),
        ("dev-detail-info-close", false),
    ] {
        let button = cx.debug_bounds(key).unwrap();
        cx.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("dev-detail-info").is_some(), open);
        assert_eq!(cx.debug_bounds("dev-detail-app-grid").unwrap(), grid);
        assert_eq!(cx.debug_bounds("dev-detail-clipboard").unwrap(), clips);
    }
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-app-grid").is_none());
    assert!(cx.debug_bounds("dev-detail-info").is_none());
    assert!(cx.debug_bounds("dev-detail-all-apps").is_some());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Mirror, cx, |snapshot| {
            snapshot.recent_apps.truncate(4);
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-app-3").is_some());
    assert!(cx.debug_bounds("dev-detail-all-apps").is_none());
}

#[gpui::test]
fn clipboard_actions_are_separate_from_row_copy(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    let mut events = cx.events::<PageEvent, _>(&page);
    let mut size = crate::gpui_app::workspace_window_sizes(true).1;
    size.width -= px(SIDEBAR_WIDTH_PX);
    cx.simulate_resize(size);
    page.update(cx, |page, cx| {
        page.show_detail("example-phone".into(), cx);
        page.update_snapshot(Domain::Clipboard, cx, |snapshot| {
            snapshot.history = vec![ClipboardItemView::from_json(&serde_json::json!({
                "id": 1,
                "content": "示例内容",
                "source_device_name": "示例手机",
                "source_device_id": "example-phone",
                "is_across_devices": true,
            }))]
            .into();
            snapshot.history_more = true;
        });
    });
    cx.run_until_parked();
    for selector in [
        "clipboard-row-1",
        "clipboard-favorite-1",
        "clipboard-detail-1",
        "dev-detail-all-clip-btn",
    ] {
        let button = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
    }
    assert!(
        matches!(events.try_recv(), Ok(PageEvent::CopyClipboard(item)) if item.content == "示例内容")
    );
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::ToggleClipboardFavorite(1))
    ));
    assert!(
        matches!(events.try_recv(), Ok(PageEvent::OpenItemDetail(item)) if item.source_device_id.as_deref() == Some("example-phone"))
    );
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::Navigate(SidebarNavItem::Clipboard))
    ));
    assert!(events.try_recv().is_err());
}

#[gpui::test]
fn device_info_hides_stale_network_and_resets_on_reentry(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| detail_workspace(&backend, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let toggle = cx.debug_bounds("dev-detail-toggle-info").unwrap();
    let title = cx.debug_bounds("dev-detail-name").unwrap();
    cx.simulate_click(title.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-info").is_none());
    let battery = cx.debug_bounds("dev-detail-battery").unwrap();
    cx.simulate_click(battery.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-info").is_none());
    cx.simulate_click(toggle.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-ssid").is_some());
    assert!(cx.debug_bounds("dev-detail-ip").is_some());
    assert!(cx.debug_bounds("dev-detail-wifi").is_some());
    assert!(cx.debug_bounds("dev-detail-bluetooth").is_some());
    assert!(cx.debug_bounds("dev-detail-screen").is_some());
    assert_eq!(cx.debug_bounds("dev-detail-toggle-info").unwrap(), toggle);
    assert!(cx.debug_bounds("dev-detail-app-0").is_some());
    assert!(cx.debug_bounds("clipboard-row-1").is_some());

    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].sync_capable = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-info").is_some());
    for field in [
        "dev-detail-ssid",
        "dev-detail-ip",
        "dev-detail-wifi",
        "dev-detail-bluetooth",
        "dev-detail-battery",
        "dev-detail-screen",
    ] {
        assert!(cx.debug_bounds(field).is_none());
    }
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-info").is_none());
}

#[gpui::test]
fn file_actions_keep_their_target_with_both_lists_visible(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    let mut events = cx.events::<PageEvent, _>(&page);
    let mut size = crate::gpui_app::workspace_window_sizes(true).1;
    size.width -= px(SIDEBAR_WIDTH_PX);
    cx.simulate_resize(size);
    page.update(cx, |page, cx| {
        page.show_detail("example-phone".into(), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_some());
    assert!(cx.debug_bounds("dev-detail-clipboard").is_some());
    let send = cx.debug_bounds("dev-detail-send-file-btn").unwrap();
    let browse = cx.debug_bounds("dev-detail-remote-files-btn").unwrap();
    // 分别点击圆形图标和下方文字，确保缩小图标后仍可用整个按钮触发操作。
    cx.simulate_click(
        point(send.center().x, send.top() + px(17.0)),
        Default::default(),
    );
    cx.simulate_click(
        point(browse.center().x, browse.bottom() - px(9.0)),
        Default::default(),
    );
    cx.run_until_parked();
    assert!(
        matches!(events.try_recv(), Ok(PageEvent::SendFiles(Some(id))) if id == "example-phone")
    );
    assert!(
        matches!(events.try_recv(), Ok(PageEvent::OpenRemoteFiles(id)) if id == "example-phone")
    );
    assert!(events.try_recv().is_err());
}
