//! 用隔离快照检查互传的工作台布局和点击分发，不打开真实文件或发起传输。

use super::*;
use crate::application_api::{AppSnapshot, DeviceInfo, MiShareTransferView, TransferPhase};
use crate::gpui_app::store::test_support::TestBackend;
use crate::gpui_app::views::mishare_window::MiShareConfirmWindow;
use gpui::{point, px, size, FileDropEvent, MouseButton, TestAppContext, VisualTestContext};
use std::time::Duration;

mod direct;
mod snap;

fn assert_cards_extend_behind_corners(cx: &mut VisualTestContext) {
    let layer = cx.debug_bounds("mishare-device-layer").unwrap();
    let panel = cx.debug_bounds("mishare-grip").unwrap();
    assert_eq!(
        layer.bottom() - panel.top(),
        px(crate::gpui_app::components::RADIUS_CARD_LG)
    );
}

fn workspace(
    backend: &TestBackend,
    device_count: usize,
    cx: &mut Context<InterconnectWorkspace>,
) -> InterconnectWorkspace {
    // 清空和删除只核对界面快照的即时变化，让测试后端同步取消持久化，避免跨线程唤醒 GPUI 测试调度器。
    backend.client.system().shutdown();
    let devices = (0..device_count)
        .map(|idx| {
            DeviceInfo::from_json(&serde_json::json!({
                "device_id": format!("example-{idx}"),
                "device_name": "用于检查截断的示例手机".repeat(6),
                "device_type": "xiaomi_phone",
                "sync_capable": true,
                "connection_state": "connected",
            }))
        })
        .collect::<Vec<_>>();
    let transfers = (0..60)
        .map(|idx| {
            let mut item = MiShareTransferView::from_json(&serde_json::json!({
                "transfer_id": format!("example-transfer-{idx}"),
                "file_name": format!("{}.pdf", "长文件名".repeat(40)),
                "peer_device_name": "长设备名".repeat(40),
                "is_inbound": idx % 2 == 0,
                "is_complete": idx > 0 && idx != 2,
                "failed": idx == 2,
                "total_bytes": 2048, "transferred_bytes": 512,
            }));
            if idx == 0 {
                item.phase = TransferPhase::Transferring;
            } else if idx == 1 {
                item.file_path = Some(std::env::current_exe().unwrap());
            }
            item
        })
        .collect::<Vec<_>>();
    let snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        devices: devices.into(),
        transfers: transfers.into(),
        ..Default::default()
    };
    let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
    let mut workspace = InterconnectWorkspace::with_services(services, cx);
    workspace.route.nav = SidebarNavItem::MiShare;
    workspace
}

#[gpui::test]
fn mishare_shows_compact_cards_responsive_columns_and_routes_clicks_and_drops(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 3, cx));
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for viewport in [initial, minimum] {
        cx.simulate_resize(viewport);
        cx.run_until_parked();
        let first = cx.debug_bounds("device-card-0").unwrap();
        let second = cx.debug_bounds("device-card-1").unwrap();
        let send = cx.debug_bounds("mishare-send-1").unwrap();
        let image = cx.debug_bounds("mishare-image-1").unwrap();
        let name = cx.debug_bounds("device-name-1").unwrap();
        let subtitle = cx.debug_bounds("device-subtitle-1").unwrap();
        assert_eq!(first.size.height, px(82.0));
        assert_eq!(second.size.height, px(82.0));
        assert_eq!(cx.debug_bounds("mishare-drop-prompt-1"), Some(subtitle));
        assert!(image.right() < name.left() && name.right() < send.left());
        assert!(send.right() < second.right() && image.left() > second.left());
        let active = cx.debug_bounds("mishare-transfer-0").unwrap();
        assert_eq!(first.left(), active.left());
        assert_eq!(first.top(), second.top());
        assert!(first.right() < second.left());
        assert!(first.bottom() < active.top());
        let toggle = cx.debug_bounds("mishare-device-toggle").unwrap();
        assert!(toggle.left() > cx.debug_bounds("page-title").unwrap().right());
        assert!(toggle.right() < cx.debug_bounds("page-actions").unwrap().left());
        let direct = cx.debug_bounds("mishare-direct").unwrap();
        let directory = cx.debug_bounds("mishare-open-dl-dir").unwrap();
        assert!(cx.debug_bounds("mishare-strip-next").unwrap().right() < direct.left());
        assert!(direct.right() < directory.left());
        assert!(directory.right() <= cx.debug_bounds("page-tools").unwrap().right() + px(1.0));
        assert!(cx.debug_bounds("mishare-strip-prev").is_some());
        assert!(cx.debug_bounds("mishare-strip-next").is_some());
        assert!(cx.debug_bounds("device-card-2").is_none());
        assert_eq!(second.right(), active.right());
    }

    // 宽窗口下 3 台设备自适应一行三列，不再显示多余的展开切换按钮。
    cx.simulate_resize(size(px(1200.0), px(750.0)));
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let second = cx.debug_bounds("device-card-1").unwrap();
    let third = cx.debug_bounds("device-card-2").unwrap();
    let active = cx.debug_bounds("mishare-transfer-0").unwrap();
    assert_eq!(first.top(), second.top());
    assert_eq!(second.top(), third.top());
    assert!(first.right() < second.left() && second.right() < third.left());
    assert_eq!(third.right(), active.right());
    assert!(cx.debug_bounds("mishare-device-toggle").is_none());
    assert!(cx.debug_bounds("mishare-strip-next").is_none());

    cx.simulate_resize(initial);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let progress = cx.debug_bounds("mishare-progress-0").unwrap();
    let history = cx.debug_bounds("mishare-history-header").unwrap();
    let grip = cx.debug_bounds("mishare-grip").unwrap().center();
    let pulled = point(grip.x, grip.y + px(75.0));
    cx.simulate_mouse_down(grip, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(pulled, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-grip").unwrap().center(), pulled);
    assert_cards_extend_behind_corners(cx);
    cx.simulate_mouse_up(pulled, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-grip").unwrap().center(), pulled);
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    let third = cx.debug_bounds("device-card-2").unwrap();
    assert!(third.top() > first.bottom());
    assert!(cx.debug_bounds("mishare-grip").unwrap().top() > third.bottom());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-0")
        );
    });

    let send = cx.debug_bounds("mishare-send-2").unwrap();
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple && !options.directories);
        None
    });
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-2")
        );
    });

    let up = cx.debug_bounds("mishare-grip").unwrap().center();
    cx.simulate_mouse_down(up, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(grip, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(grip, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-progress-0"), Some(progress));
    assert_eq!(cx.debug_bounds("mishare-history-header"), Some(history));
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    assert!(cx.debug_bounds("device-card-2").is_none());
    // 以空路径集合验证拖放命中，避免将真实文件提交给传输服务。
    let position = cx.debug_bounds("device-card-1").unwrap().center();
    cx.simulate_event(FileDropEvent::Entered {
        position,
        paths: Default::default(),
    });
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_paths());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-1")
        );
    });
}

#[gpui::test]
fn mishare_drag_expands_all_devices_immediately_and_drops_on_a_hidden_peer(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 7, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let send = cx.debug_bounds("mishare-send-0").unwrap().center();
    let body = cx.debug_bounds("page-body").unwrap();
    assert!(cx.debug_bounds("device-card-6").is_none());
    cx.simulate_event(FileDropEvent::Entered {
        position: send,
        paths: Default::default(),
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-drag-hint").is_some());
    assert!(cx.debug_bounds("mishare-grip").is_none());
    assert!(cx.debug_bounds("mishare-send-0").is_none());
    let compact = cx.debug_bounds("device-card-0").unwrap();
    let prompt = cx.debug_bounds("mishare-drop-prompt-0").unwrap();
    let name = cx.debug_bounds("device-name-0").unwrap();
    let image = cx.debug_bounds("mishare-image-0").unwrap();
    assert_eq!(compact.size.height, px(82.0));
    assert_eq!(cx.debug_bounds("device-subtitle-0"), Some(prompt));
    assert!(image.top() > compact.top() && image.bottom() < compact.bottom());
    assert!(image.right() < name.left() && prompt.left() == name.left());
    assert!(prompt.top() > name.bottom() && prompt.bottom() < compact.bottom());
    assert!(prompt.right() <= name.right());
    for name in [
        "device-card-0",
        "device-card-1",
        "device-card-2",
        "device-card-3",
        "device-card-4",
        "device-card-5",
        "device-card-6",
    ] {
        let card = cx.debug_bounds(name).unwrap();
        assert!(body.contains(&card.center()));
        assert!(card.bottom() <= body.bottom());
    }
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-0")
        );
    });
    let position = cx.debug_bounds("mishare-image-5").unwrap().center();
    cx.simulate_event(FileDropEvent::Pending { position });
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-drag-hint").is_none());
    assert!(cx.debug_bounds("mishare-grip").is_some());
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    assert!(cx.debug_bounds("device-card-4").is_none());
    assert!(!cx.did_prompt_for_paths());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-5")
        );
    });
}

fn advance_frame(cx: &mut VisualTestContext, millis: u64) {
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(Duration::from_millis(millis));
    cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
}

#[gpui::test]
fn mishare_pager_buttons_step_and_wheel_does_not_hijack_expand_or_fold(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let second = cx.debug_bounds("device-card-1").unwrap();
    let grip = cx.debug_bounds("mishare-grip").unwrap();

    // 收起态在顶部继续向上滚轮，不得自动弹开设备网格。
    let body_center = cx.debug_bounds("page-body").unwrap().center();
    cx.simulate_event(gpui::ScrollEvent {
        position: body_center,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(90.))),
        ..Default::default()
    });
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("mishare-grip"), Some(grip));
    assert!(cx.debug_bounds("device-card-2").is_none());

    // 显式翻页按钮逐台切换可见设备。
    let next = cx.debug_bounds("mishare-strip-next").unwrap().center();
    let prev = cx.debug_bounds("mishare-strip-prev").unwrap().center();
    cx.simulate_click(next, Default::default());
    advance_frame(cx, 240);
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));
    assert_eq!(cx.debug_bounds("device-card-2"), Some(second));
    assert!(cx.debug_bounds("device-card-0").is_none());
    cx.simulate_click(next, Default::default());
    advance_frame(cx, 240);
    assert_eq!(cx.debug_bounds("device-card-2"), Some(first));
    assert_eq!(cx.debug_bounds("device-card-3"), Some(second));
    cx.simulate_click(prev, Default::default());
    advance_frame(cx, 240);
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));
    assert_eq!(cx.debug_bounds("device-card-2"), Some(second));

    // 在卡片上轻微拖动再松手不再劫持为横滑，而是正常触发文件选择。
    let start = cx.debug_bounds("mishare-send-2").unwrap().center();
    let end = point(start.x - px(12.), start.y + px(2.));
    cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-2")
        );
    });

    // 展开态在设备区向下滚轮，只会滚动下方记录面板而不会误触发收起设备网格。
    cx.simulate_click(grip.center(), Default::default());
    advance_frame(cx, 200);
    assert!(cx.debug_bounds("device-card-2").is_some());
    cx.simulate_event(gpui::ScrollEvent {
        position: first.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-80.))),
        ..Default::default()
    });
    advance_frame(cx, 200);
    assert!(cx.debug_bounds("device-card-0").is_some());
    assert!(cx.debug_bounds("device-card-2").is_some());
}

#[gpui::test]
fn mishare_trackpad_keeps_the_visible_pair_through_drop_and_resize(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 5, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let second = cx.debug_bounds("device-card-1").unwrap();
    let grip = cx.debug_bounds("mishare-grip").unwrap();
    let swipe = |dx, dy| gpui::ScrollEvent {
        position: first.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(dx), px(dy))),
        ..Default::default()
    };
    cx.simulate_event(swipe(-1800., -65.));
    advance_frame(cx, 400);
    assert_eq!(cx.debug_bounds("mishare-grip"), Some(grip));
    assert_eq!(cx.debug_bounds("device-card-3"), Some(first));
    assert_eq!(cx.debug_bounds("device-card-4"), Some(second));
    cx.simulate_event(swipe(95., 44.));
    advance_frame(cx, 400);
    assert_eq!(cx.debug_bounds("device-card-2"), Some(first));
    assert_eq!(cx.debug_bounds("device-card-3"), Some(second));
    assert!(cx.debug_bounds("device-card-4").is_none());

    let position = cx.debug_bounds("mishare-send-3").unwrap().center();
    cx.simulate_event(FileDropEvent::Entered {
        position,
        paths: Default::default(),
    });
    cx.run_until_parked();
    assert!(cx
        .debug_bounds("device-card-3")
        .unwrap()
        .contains(&position));
    assert!(cx.debug_bounds("device-card-0").is_some());
    cx.simulate_event(FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-3"), Some(second));
    // 宽窗口切换为 3 列，锚点设备仍保持在左侧，同时展示后续两台。
    cx.simulate_resize(size(px(1200.), px(750.)));
    cx.run_until_parked();
    let left = cx.debug_bounds("device-card-2").unwrap();
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |s| s.devices.swap(2, 1));
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-1"), Some(left));
    cx.simulate_event(swipe(2000., 0.));
    advance_frame(cx, 400);
    assert_eq!(cx.debug_bounds("device-card-0"), Some(left));
}

#[gpui::test]
fn mishare_wheel_and_file_drop_before_snap_keep_the_target(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let position = cx.debug_bounds("mishare-send-1").unwrap().center();
    cx.simulate_event(gpui::ScrollEvent {
        position,
        modifiers: gpui::Modifiers {
            shift: true,
            ..Default::default()
        },
        delta: gpui::ScrollDelta::Lines(point(0., -1.)),
        ..Default::default()
    });
    advance_frame(cx, 300);
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));

    let swipe = gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(point(px(-280.), px(0.))),
        ..Default::default()
    };
    cx.simulate_event(swipe.clone());
    cx.simulate_event(gpui::ScrollEvent {
        position,
        touch_phase: gpui::TouchPhase::Cancelled,
        ..Default::default()
    });
    advance_frame(cx, 300);
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));
    cx.simulate_event(swipe);
    cx.run_until_parked();
    assert!(cx
        .debug_bounds("device-card-3")
        .unwrap()
        .contains(&position));
    cx.simulate_event(FileDropEvent::Entered {
        position,
        paths: Default::default(),
    });
    advance_frame(cx, 300);
    assert!(cx
        .debug_bounds("device-card-3")
        .unwrap()
        .contains(&position));
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-3")
        );
    });
}

#[gpui::test]
fn mishare_cancel_preserves_manual_expansion_without_sending(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 5, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let toggle = cx.debug_bounds("mishare-device-toggle").unwrap().center();
    let away = cx.debug_bounds("page-title").unwrap().center();
    cx.simulate_click(toggle, Default::default());
    advance_frame(cx, 200);
    let last = cx.debug_bounds("device-card-4").unwrap();
    let grip = cx.debug_bounds("mishare-grip").unwrap();
    cx.simulate_mouse_move(toggle, None, Default::default());
    assert!(cx.debug_bounds("mishare-drag-hint").is_none());
    assert!(cx.debug_bounds("device-card-0").is_some());
    cx.simulate_event(FileDropEvent::Entered {
        position: toggle,
        paths: Default::default(),
    });
    assert!(cx.debug_bounds("device-card-4").is_some());
    assert!(cx.debug_bounds("mishare-grip").is_none());
    cx.simulate_event(FileDropEvent::Exited);
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-drag-hint").is_none());
    assert_eq!(cx.debug_bounds("device-card-4"), Some(last));
    assert_eq!(cx.debug_bounds("mishare-grip"), Some(grip));
    cx.simulate_event(FileDropEvent::Entered {
        position: toggle,
        paths: Default::default(),
    });
    cx.simulate_event(FileDropEvent::Pending { position: away });
    cx.simulate_event(FileDropEvent::Submit { position: away });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-4"), Some(last));
    assert!(cx.debug_bounds("mishare-drag-hint").is_none());
    assert!(!cx.did_prompt_for_paths());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-0")
        );
    });
}

#[gpui::test]
fn mishare_drag_reflows_on_resize_and_closes_on_navigation(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 4, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    let position = cx.debug_bounds("mishare-device-toggle").unwrap().center();
    cx.simulate_event(FileDropEvent::Entered {
        position,
        paths: Default::default(),
    });
    assert!(cx.debug_bounds("mishare-drag-hint").is_some());
    cx.simulate_resize(size(px(1200.0), px(750.0)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-device-toggle").is_none());
    assert!(cx.debug_bounds("mishare-drag-hint").is_some());
    assert!(cx.debug_bounds("device-card-3").is_some());
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-drag-hint").is_some());
    for tab in [SidebarNavItem::FindDevice, SidebarNavItem::MiShare] {
        root.update(cx, |root, cx| root.select_sidebar_item(tab, cx));
        cx.run_until_parked();
    }
    assert!(cx.debug_bounds("mishare-device-toggle").is_some());
    assert!(cx.debug_bounds("device-card-2").is_none());
    cx.simulate_event(FileDropEvent::Exited);
}

#[gpui::test]
fn mishare_sheet_scrolls_over_fixed_devices_without_clicking_through(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 3, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let send = cx.debug_bounds("mishare-send-0").unwrap();
    let card0 = cx.debug_bounds("device-card-0").unwrap();
    let card1 = cx.debug_bounds("device-card-1").unwrap();
    let panel = cx.debug_bounds("mishare-sheet-top").unwrap();
    let body = cx.debug_bounds("page-body").unwrap();
    let scrollbar = cx.debug_bounds("mishare-panel-scrollbar").unwrap();
    assert!(scrollbar.left() >= card0.left() && scrollbar.right() <= card1.right());
    assert!(scrollbar.top() >= panel.top() && scrollbar.bottom() <= body.bottom());

    let position = body.center();
    let scroll = |dy| gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(dy))),
        ..Default::default()
    };
    cx.simulate_event(scroll(-300.0));
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-send-0"), Some(send));
    // 吸顶后标题保持原有的内容起点，筛选栏仍可交互。
    let sticky = cx.debug_bounds("mishare-history-header").unwrap();
    assert_eq!(
        cx.debug_bounds("mishare-history-title").unwrap().left(),
        cx.debug_bounds("page-title").unwrap().left()
    );
    assert!(sticky.top() >= body.top() && sticky.bottom() <= body.top() + px(44.0));
    assert!(cx.debug_bounds("mishare-filters").is_some());
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_paths());
    // 顶栏按钮此时变为一键恢复设备可见，点击后回到顶部。
    let toggle = cx.debug_bounds("mishare-device-toggle").unwrap().center();
    cx.simulate_click(toggle, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-sheet-top"), Some(panel));
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
}

#[gpui::test]
fn mishare_drag_reveals_devices_from_scrolled_history_and_restores_it_on_exit(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| workspace(&backend, 7, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let position = cx.debug_bounds("page-body").unwrap().center();
    let device = cx.debug_bounds("device-card-0").unwrap();
    cx.simulate_event(gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-900.0))),
        ..Default::default()
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-0"), Some(device));
    assert!(cx.debug_bounds("mishare-sheet-top").is_none());
    let record = cx.debug_bounds("mishare-transfer-12").unwrap();
    cx.simulate_event(FileDropEvent::Entered {
        position,
        paths: Default::default(),
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-card-0").is_some());
    assert!(cx.debug_bounds("device-card-6").is_some());
    let last = cx.debug_bounds("device-card-6").unwrap();
    if let Some(panel) = cx.debug_bounds("mishare-sheet-top") {
        assert!(panel.top() > last.bottom());
    }
    cx.simulate_event(FileDropEvent::Exited);
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-0"), Some(device));
    assert_eq!(cx.debug_bounds("mishare-transfer-12"), Some(record));
}

#[gpui::test]
fn mishare_drag_scrolls_to_last_device_and_stops_at_grid_boundary(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 12, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let body = cx.debug_bounds("page-body").unwrap();
    let bottom = point(body.center().x, body.bottom() - px(8.0));
    let top = point(body.center().x, body.top() + px(8.0));
    cx.simulate_event(FileDropEvent::Entered {
        position: bottom,
        paths: Default::default(),
    });
    let last = cx.debug_bounds("device-card-11").unwrap();
    assert!(last.top() > body.bottom());
    advance_frame(cx, 120);
    assert_eq!(cx.debug_bounds("device-card-11"), Some(last));
    advance_frame(cx, 900);
    let revealed = cx.debug_bounds("device-card-11").unwrap();
    assert_eq!(revealed.bottom(), body.bottom());
    cx.simulate_event(FileDropEvent::Pending { position: top });
    advance_frame(cx, 380);
    cx.simulate_event(FileDropEvent::Pending {
        position: body.center(),
    });
    let stopped = cx.debug_bounds("device-card-11").unwrap();
    assert!(stopped.top() > revealed.top());
    advance_frame(cx, 500);
    assert_eq!(cx.debug_bounds("device-card-11"), Some(stopped));
    cx.simulate_event(FileDropEvent::Pending { position: bottom });
    advance_frame(cx, 900);
    let position = cx.debug_bounds("device-card-11").unwrap().center();
    assert!(body.contains(&position));
    cx.simulate_event(FileDropEvent::Pending { position });
    cx.simulate_event(FileDropEvent::Submit { position });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-device-toggle").is_some());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-11")
        );
    });
}

#[gpui::test]
fn mishare_grip_toggles_and_last_visible_device_receives_clicks(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 7, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let grip = cx.debug_bounds("mishare-grip").unwrap().center();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let short = point(grip.x, grip.y + px(12.0));
    cx.simulate_mouse_down(grip, MouseButton::Left, Default::default());
    cx.simulate_mouse_move(short, MouseButton::Left, Default::default());
    cx.simulate_mouse_up(short, MouseButton::Left, Default::default());
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("mishare-grip").unwrap().center(), grip);
    assert!(cx.debug_bounds("device-card-2").is_none());

    cx.simulate_click(grip, Default::default());
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    let opened = cx.debug_bounds("mishare-grip").unwrap();
    // 紧凑卡片下 7 台设备完整铺开，末台设备无需额外滚动即可直接点击。
    let last = cx.debug_bounds("mishare-send-6").unwrap();
    assert!(last.bottom() < opened.top());
    cx.simulate_click(last.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-6")
        );
    });
    cx.simulate_click(opened.center(), Default::default());
    advance_frame(cx, 200);
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    assert!(cx.debug_bounds("device-card-2").is_none());
}

#[gpui::test]
fn mishare_pull_scrolls_many_devices_and_resets_when_account_changes(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 12, cx));
    let minimum = crate::gpui_app::workspace_window_sizes(true).1;
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    let first = cx.debug_bounds("device-card-0").unwrap();
    let body = cx.debug_bounds("page-body").unwrap();
    let position = body.center();
    let scroll = |dy| gpui::ScrollEvent {
        position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(dy))),
        ..Default::default()
    };
    let folded = cx.debug_bounds("mishare-grip").unwrap();
    cx.simulate_event(scroll(-900.0));
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-sheet-top").is_none());
    cx.simulate_event(scroll(1200.0));
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-grip"), Some(folded));
    assert!(cx.debug_bounds("device-card-2").is_none());
    // 显式展开超长设备列表后，底部仍保留拉手与传输记录标题栏。
    let toggle = cx.debug_bounds("mishare-device-toggle").unwrap().center();
    cx.simulate_click(toggle, Default::default());
    advance_frame(cx, 240);
    let grip = cx.debug_bounds("mishare-grip").unwrap();
    assert!(grip.top() > folded.top());
    assert!(grip.bottom() <= body.bottom());
    assert_cards_extend_behind_corners(cx);
    assert!(cx.debug_bounds("device-card-11").unwrap().bottom() > grip.top());
    cx.simulate_event(scroll(-320.0));
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-grip"), Some(grip));
    assert!(cx.debug_bounds("device-card-11").unwrap().bottom() < grip.top());

    cx.simulate_resize(size(px(1200.0), px(750.0)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-card-11").is_some());
    assert!(cx.debug_bounds("device-card-10").is_some());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| snapshot.devices.swap(6, 4));
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-card-6").is_some());

    cx.simulate_resize(minimum);
    cx.run_until_parked();
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| snapshot.devices.truncate(4));
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    assert!(cx.debug_bounds("device-card-3").is_some());
    assert!(cx.debug_bounds("device-card-4").is_none());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Account, cx, |snapshot| {
            snapshot.account_user_id = "example-other-account".into();
        });
    });
    cx.run_until_parked();
    root.update(cx, |root, cx| {
        root.route.nav = SidebarNavItem::MiShare;
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-card-0"), Some(first));
    assert!(cx.debug_bounds("device-card-2").is_none());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].device_type = "watch".into();
            snapshot.devices[2].device_type = "speaker".into();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-device-toggle").is_none());
    assert!(cx.debug_bounds("mishare-grip").is_none());
    assert!(cx.debug_bounds("device-card-0").is_none());
    assert_eq!(cx.debug_bounds("device-card-1"), Some(first));
    assert!(cx.debug_bounds("device-card-3").is_some());
}

#[gpui::test]
fn mishare_filters_only_history_and_disarms_clear(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let progress = cx.debug_bounds("mishare-progress-0").unwrap();
    let header = cx.debug_bounds("mishare-history-header").unwrap();
    let row = cx.debug_bounds("mishare-transfer-1").unwrap();
    let filename = cx.debug_bounds("mishare-filename-1").unwrap();
    let actions = cx.debug_bounds("mishare-actions-1").unwrap();
    assert!(progress.bottom() < header.top() && header.bottom() < row.top());
    assert!(filename.right() < actions.left() && actions.right() <= row.right());
    assert!(cx.debug_bounds("mishare-open-1").is_some());
    assert!(cx.debug_bounds("mishare-open-3").is_none());
    assert!(cx.debug_bounds("mishare-transfer-59").is_none());

    let clear = cx.debug_bounds("mishare-clear").unwrap().center();
    cx.simulate_click(clear, Default::default());
    cx.run_until_parked();
    assert_eq!(
        root.read_with(cx, |root, cx| root.snapshot(cx).transfers.len()),
        60
    );
    for (pick, sent, received) in [
        (0usize, true, false),
        (1usize, false, true),
        (2usize, true, true),
    ] {
        // 切换筛选后「清空」按钮可能显隐，每次点击前按当前实时边界计算目标分段位置。
        let tabs = cx.debug_bounds("mishare-filters").unwrap();
        let sixth = tabs.size.width / 6.0;
        let x = match pick {
            0 => tabs.center().x,
            1 => tabs.right() - sixth,
            _ => tabs.left() + sixth,
        };
        cx.simulate_click(point(x, tabs.center().y), Default::default());
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("mishare-progress-0"), Some(progress));
        assert_eq!(cx.debug_bounds("mishare-transfer-1").is_some(), sent);
        assert_eq!(cx.debug_bounds("mishare-transfer-2").is_some(), received);
        assert_eq!(cx.debug_bounds("mishare-clear").is_some(), sent && received);
    }
    cx.simulate_click(clear, Default::default());
    cx.run_until_parked();
    assert_eq!(
        root.read_with(cx, |root, cx| root.snapshot(cx).transfers.len()),
        60
    );
    cx.simulate_click(clear, Default::default());
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        let snapshot = root.snapshot(cx);
        assert_eq!(snapshot.transfers.len(), 1);
        assert_eq!(snapshot.transfers[0].transfer_id, "example-transfer-0");
    });
}

#[gpui::test]
fn mishare_hover_keeps_open_in_place_and_deletes_only_the_target_row(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let name = cx.debug_bounds("mishare-filename-1").unwrap();
    let open = cx.debug_bounds("mishare-open-1").unwrap();
    // 「打开所在目录」在历史行上常显，悬停仅浮现「删除记录」。
    let folder = cx.debug_bounds("mishare-directory-1").unwrap();
    cx.simulate_mouse_move(name.center(), None, Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("mishare-directory-1"), Some(folder));
    let remove = cx.debug_bounds("mishare-delete-1").unwrap();
    assert_eq!(cx.debug_bounds("mishare-open-1"), Some(open));
    assert_eq!(cx.debug_bounds("mishare-filename-1"), Some(name));
    assert!(remove.right() < folder.left() && folder.right() < open.left());
    cx.simulate_click(remove.center(), Default::default());
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        let snapshot = root.snapshot(cx);
        assert_eq!(snapshot.transfers.len(), 59);
        assert_eq!(snapshot.transfers[0].transfer_id, "example-transfer-0");
        assert_eq!(snapshot.transfers[1].transfer_id, "example-transfer-2");
    });
}

#[gpui::test]
fn mishare_empty_targets_preserve_history_and_link_to_settings(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 0, cx));
    assert!(cx.debug_bounds("mishare-no-targets").is_some());
    assert_eq!(
        cx.debug_bounds("mishare-empty-device-icon").unwrap().left(),
        cx.debug_bounds("page-title").unwrap().left()
    );
    assert!(cx.debug_bounds("mishare-open-settings").is_none());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snapshot| {
            snapshot.cross_device_flow_enabled = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-transfer-1").is_some());
    let settings = cx.debug_bounds("mishare-open-settings").unwrap();
    cx.simulate_click(settings.center(), Default::default());
    cx.run_until_parked();
    assert!(root.read_with(cx, |root, _| root.is_control_open()));
}

#[gpui::test]
fn mishare_offline_device_renders_compactly(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 1, cx));
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].connection_state = "offline".into();
        });
    });
    cx.run_until_parked();
    let card = cx.debug_bounds("device-card-0").unwrap();
    assert_eq!(card.size.height, px(82.0));
    assert!(cx.debug_bounds("mishare-send-0").is_some());
}

#[gpui::test]
fn mishare_external_send_stages_files_expands_devices_and_sends_without_prompt(
    cx: &mut TestAppContext,
) {
    let temp_file = std::env::temp_dir().join(format!(
        "xi-mishare-stage-{}.txt",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temp_file, "demo").expect("创建待发送测试文件");

    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| {
        let mut root = workspace(&backend, 4, cx);
        root.route.nav = SidebarNavItem::Clipboard;
        root
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    advance_frame(cx, 240);

    root.read_with(cx, |root, cx| {
        assert_eq!(root.sidebar_nav(), SidebarNavItem::MiShare);
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 1);
    });
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_some());
    assert!(cx.debug_bounds("device-card-3").is_some());

    // 点击设备卡片应直接消耗暂存文件并发起发送，不再弹出文件选择框。
    let target_send = cx.debug_bounds("mishare-send-3").unwrap().center();
    cx.simulate_click(target_send, Default::default());
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_paths());
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 0);
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-3")
        );
    });

    let _ = std::fs::remove_file(&temp_file);
}

#[gpui::test]
fn mishare_external_send_cancel_escape_and_account_switch_clear_pending_files(
    cx: &mut TestAppContext,
) {
    let temp_file = std::env::temp_dir().join(format!(
        "xi-mishare-cancel-{}.txt",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temp_file, "demo").expect("创建取消测试文件");

    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    // 1. 点击取消按钮清空暂存，并恢复点击卡片弹出文件选择器行为。
    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    cx.run_until_parked();
    let cancel = cx.debug_bounds("mishare-pending-send-cancel").unwrap().center();
    cx.simulate_click(cancel, Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 0);
    });
    let send = cx.debug_bounds("mishare-send-0").unwrap().center();
    cx.simulate_click(send, Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);

    // 2. 按 Escape 清空暂存。
    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_some());
    cx.update(|window, app| {
        workspace_escape(&root, window, app);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());

    // 3. 切换账号代次清空暂存。
    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_some());
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Account, cx, |snapshot| {
            snapshot.account_user_id = "example-switched".into();
        });
    });
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 0);
    });

    let _ = std::fs::remove_file(&temp_file);
}

fn workspace_escape(
    root: &Entity<InterconnectWorkspace>,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    root.update(cx, |root, cx| {
        root.on_cancel_or_back(&shortcuts::CancelOrBack, window, cx);
    });
}

#[gpui::test]
fn mishare_external_send_rejects_directory_only_and_logged_out_state(cx: &mut TestAppContext) {
    let temp_dir = std::env::temp_dir().join(format!(
        "xi-mishare-dir-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&temp_dir).expect("创建测试目录");

    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    cx.run_until_parked();

    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_dir.clone()], cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("mishare-pending-send-banner").is_none());
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 0);
        assert_eq!(
            root.feedback.read(cx).message().as_deref(),
            Some("小米互传暂不支持直接发送文件夹，请选择文件")
        );
    });

    // 未登录时调用不得切出登录页，并应给出登录提示。
    let temp_file = temp_dir.join("demo.txt");
    std::fs::write(&temp_file, "demo").expect("创建未登录测试文件");
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Account, cx, |snapshot| {
            snapshot.logged_in = false;
        });
    });
    cx.run_until_parked();
    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        assert!(!root.snapshot(cx).logged_in);
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 0);
        assert_eq!(
            root.feedback.read(cx).message().as_deref(),
            Some("请先登录小米账号后再使用小米互传发送")
        );
    });

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[gpui::test]
fn mishare_offline_device_blocks_click_and_drop_without_triggering_send(cx: &mut TestAppContext) {
    let temp_file = std::env::temp_dir().join(format!(
        "xi-mishare-offline-{}.txt",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temp_file, "demo").expect("创建离线测试文件");

    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| workspace(&backend, 2, cx));
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].connection_state = "offline".into();
        });
    });
    cx.run_until_parked();

    // 离线设备卡片点击不触发文件选择器，也不改变当前选中设备。
    let offline_send = cx.debug_bounds("mishare-send-0").unwrap().center();
    cx.simulate_click(offline_send, Default::default());
    cx.run_until_parked();
    assert!(!cx.did_prompt_for_paths());
    root.read_with(cx, |root, cx| {
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-0")
        );
    });

    // 先切换到在线设备，验证点击或拖放到离线设备不会抢占目标或消耗暂存文件。
    let online_send = cx.debug_bounds("mishare-send-1").unwrap().center();
    cx.simulate_click(online_send, Default::default());
    cx.run_until_parked();
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();

    root.update(cx, |root, cx| {
        root.open_mishare_send(vec![temp_file.clone()], cx);
    });
    cx.run_until_parked();
    let offline_card = cx.debug_bounds("device-card-0").unwrap().center();
    cx.simulate_click(offline_card, Default::default());
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 1);
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-1")
        );
    });

    cx.simulate_event(FileDropEvent::Entered {
        position: offline_card,
        paths: Default::default(),
    });
    cx.simulate_event(FileDropEvent::Submit {
        position: offline_card,
    });
    cx.run_until_parked();
    root.read_with(cx, |root, cx| {
        assert_eq!(root.mishare.read(cx).pending_send_count_for_test(), 1);
        assert_eq!(
            root.mishare.read(cx).selected_device_for_test(),
            Some("example-1")
        );
    });

    let _ = std::fs::remove_file(&temp_file);
}

#[gpui::test]
fn mishare_direct_warning_wraps_without_truncating_on_narrow_viewport(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    backend.client.system().shutdown();
    let (_, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        crate::gpui_app::views::mishare::MiShareView::new(services, cx)
    });
    cx.simulate_resize(size(px(720.0), px(420.0)));
    cx.run_until_parked();

    let direct = cx.debug_bounds("mishare-direct").unwrap().center();
    cx.simulate_click(direct, Default::default());
    cx.run_until_parked();
    let wide_warning = cx.debug_bounds("mishare-direct-warning").unwrap();

    // 收窄至 280px 视图后，直连断网风险提示不再单行截断，而是自然折行并撑高横幅。
    cx.simulate_resize(size(px(280.0), px(420.0)));
    cx.run_until_parked();

    let narrow_banner = cx.debug_bounds("mishare-pending-send-banner").unwrap();
    let narrow_warning = cx.debug_bounds("mishare-direct-warning").unwrap();
    assert!(narrow_banner.size.height >= px(52.0));
    assert!(narrow_warning.bottom() <= narrow_banner.bottom());
    assert!(narrow_warning.size.height > wide_warning.size.height);
}

fn confirm_window(
    sender_name: String,
    cx: &mut TestAppContext,
) -> (gpui::Entity<MiShareConfirmWindow>, &mut VisualTestContext) {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    cx.add_window_view(|window, cx| {
        MiShareConfirmWindow::new(
            "示例报告.pdf".into(),
            1024,
            sender_name,
            None,
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            window.window_handle(),
            true,
            false,
            false,
            None,
            cx,
        )
    })
}

#[gpui::test]
fn mishare_confirm_window_keeps_size_visible_beside_long_sender(cx: &mut TestAppContext) {
    let (_view, window) = confirm_window("示例手机".repeat(20), cx);
    let mut size_width = None;
    for width in [360.0, 340.0] {
        window.simulate_resize(size(px(width), px(156.0)));
        window.run_until_parked();
        let sender = window.debug_bounds("mishare-confirm-sender").unwrap();
        let file_size = window.debug_bounds("mishare-confirm-size").unwrap();
        assert_eq!(file_size.left() - sender.right(), px(8.0));
        assert_eq!(file_size.top(), sender.top());
        assert!(file_size.right() <= px(width - 16.0));
        assert_eq!(
            file_size.size.width,
            *size_width.get_or_insert(file_size.size.width)
        );
    }
}

#[gpui::test]
fn mishare_confirm_window_retains_failed_state_without_closing(cx: &mut TestAppContext) {
    use crate::gpui_app::views::mishare_window::confirm_window::ConfirmPhase;

    let save_dir = std::env::temp_dir();
    let missing_file = save_dir.join(format!(
        "xi-confirm-missing-{}.bin",
        uuid::Uuid::new_v4().simple()
    ));
    let (view, win_cx) = confirm_window("示例手机".into(), cx);
    win_cx.simulate_resize(size(px(380.0), px(180.0)));
    win_cx.run_until_parked();

    // 1. 打开不存在的已接收文件时，不静默关窗，而是保留失败结果页与重试打开入口。
    view.update(win_cx, |win, cx| {
        win.open_completed_path_for_test(missing_file.clone(), save_dir.clone(), cx);
    });
    win_cx.run_until_parked();
    view.read_with(win_cx, |win, _| {
        assert!(matches!(
            win.phase_for_test(),
            ConfirmPhase::Failed {
                saved_path: Some(_),
                ..
            }
        ));
    });
    assert!(win_cx.debug_bounds("mishare-confirm-failed-reason").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-open-dir").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-view-records").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-retry-open").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-close").is_some());

    // 2. 传输失败态（无本地文件）不显示重试打开，仍保留打开目录、查看记录与关闭。
    view.update(win_cx, |win, cx| {
        win.enter_failed_for_test("连接已中断".into(), None, save_dir.clone(), cx);
    });
    win_cx.run_until_parked();
    assert!(win_cx.debug_bounds("mishare-confirm-failed-reason").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-open-dir").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-view-records").is_some());
    assert!(win_cx.debug_bounds("mishare-failed-retry-open").is_none());
    let close_btn = win_cx
        .debug_bounds("mishare-failed-close")
        .unwrap()
        .center();

    // 3. 只有用户主动点击关闭时才移除窗口。
    win_cx.simulate_click(close_btn, Default::default());
    win_cx.run_until_parked();
    assert!(cx.update(|app| app.windows().is_empty()));
}
