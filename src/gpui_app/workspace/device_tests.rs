//! 通过 GPUI 实际布局和事件冒泡检查设备互联与详情，不启动设备发现或系统文件选择器。

mod detail;
mod info;

use super::*;
use crate::application_api::test_support::screen_state;
use crate::application_api::{
    AppSnapshot, DeviceInfo, HotspotDeviceView, RingOperation, RingPhase,
};
use crate::gpui_app::components::SIDEBAR_WIDTH_PX;
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{point, px, MouseButton, TestAppContext};

fn sample_device() -> DeviceInfo {
    DeviceInfo::from_json(&serde_json::json!({
        "device_id": "example-phone",
        "device_name": "示例手机",
        "device_type": "phone",
        "connection_state": "connected",
        "sync_capable": true,
        "transport": "wlan + ble",
        "screen_state": screen_state::ON,
    }))
}

#[gpui::test]
fn hub_centers_computer_and_keeps_selected_controls_visible(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let mut tablet = sample_device();
    tablet.id = "example-tablet".into();
    tablet.device_type = "tablet".into();
    tablet.name = "用于测试截断的超长示例平板名称".repeat(5);
    tablet.screen_state = Some(screen_state::OFF);
    let snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        mirror_devices: vec![tablet.id.clone()],
        ringfind_operations: vec![RingOperation {
            target: tablet.id.clone(),
            operation_id: 1,
            start: true,
            phase: RingPhase::Ringing,
        }],
        hotspot_devices: vec![HotspotDeviceView {
            device_id: tablet.id.clone(),
            phase: "Active".into(),
            ..Default::default()
        }],
        devices: vec![sample_device(), tablet].into(),
        ..Default::default()
    };
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [initial, minimum] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let sidebar = cx.debug_bounds("workspace-sidebar").unwrap();
        let hub = cx.debug_bounds("device-hub").unwrap();
        let computer = cx.debug_bounds("hub-computer").unwrap();
        let first = cx.debug_bounds("device-node-0").unwrap();
        let second = cx.debug_bounds("device-node-1").unwrap();
        assert_eq!(sidebar.size.width, px(SIDEBAR_WIDTH_PX));
        assert!(hub.left() > sidebar.right() && hub.right() <= size.width);
        assert_eq!(hub.center(), computer.center());
        assert!(first.left() >= hub.left() && second.right() <= hub.right());
        assert!(first.top() < second.top());
        assert!(first.right() < computer.left() && computer.right() < second.left());
        let image = cx.debug_bounds("device-image-1").unwrap();
        let name = cx.debug_bounds("device-name-1").unwrap();
        let status = cx.debug_bounds("device-status-1").unwrap();
        assert!(image.bottom() < name.top());
        assert!(name.size.width > px(0.0) && name.right() <= second.right());
        assert!(name.bottom() <= status.top() && status.bottom() <= hub.bottom());
        assert!(cx.debug_bounds("device-status-0").is_some());
        assert!(cx.debug_bounds("device-screen-0").is_none());
        assert!(cx.debug_bounds("device-screen-1").is_none());
        assert!(cx.debug_bounds("device-kind-0").is_none());
        assert!(cx.debug_bounds("device-kind-1").is_none());
        assert!(cx.debug_bounds("device-channel-0").is_some());
        assert!(cx.debug_bounds("device-wifi-0").is_some());
        assert!(cx.debug_bounds("device-ble-0").is_some());
        assert!(cx.debug_bounds("device-channel-1").is_some());
        assert!(cx.debug_bounds("device-wifi-1").is_some());
        assert!(cx.debug_bounds("device-ble-1").is_some());
        assert!(cx.debug_bounds("device-sleep-0").is_none());
        let asleep = cx.debug_bounds("device-sleep-1").unwrap();
        assert!(asleep.size.width > asleep.size.height);
        assert!((asleep.center() - image.center()).magnitude() <= 1.0);
        if cx.debug_bounds("device-actions-1").is_none() {
            cx.simulate_click(image.center(), Default::default());
        }
        cx.run_until_parked();
        assert!(cx.debug_bounds("device-actions-0").is_none());
        let toolbar = cx.debug_bounds("device-toolbar").unwrap();
        let actions = cx.debug_bounds("device-actions-1").unwrap();
        assert_eq!(toolbar.center().x, image.center().x);
        assert!(status.bottom() < toolbar.top() && toolbar.bottom() <= hub.bottom());
        assert!(actions.left() >= toolbar.left() && toolbar.right() <= hub.right());
        let send = cx.debug_bounds("device-send-1").unwrap();
        let ring = cx.debug_bounds("device-ring-1").unwrap();
        let hotspot = cx.debug_bounds("device-hotspot-1").unwrap();
        assert!(send.right() <= ring.left() && ring.right() <= hotspot.left());
        assert!(hotspot.right() <= toolbar.right());
        assert!(cx.debug_bounds("sidebar-account-footer").unwrap().bottom() <= size.height);
    }

    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[0].screen_state = None;
            snapshot.devices[1].sync_capable = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-status-0").is_some());
    assert!(cx.debug_bounds("device-status-1").is_some());
    assert!(cx.debug_bounds("device-sleep-0").is_none());
    assert!(cx.debug_bounds("device-sleep-1").is_none());
    assert!(cx.debug_bounds("device-channel-0").is_some());
    assert!(cx.debug_bounds("device-wifi-0").is_some());
    assert!(cx.debug_bounds("device-ble-0").is_some());
    assert!(cx.debug_bounds("device-channel-1").is_none());
    assert!(cx.debug_bounds("device-wifi-1").is_none());
    assert!(cx.debug_bounds("device-ble-1").is_none());
    assert!(cx.debug_bounds("device-node-1").is_some());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices.swap(0, 1);
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-actions-0").is_some());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices[1].transport = "ble".into();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-channel-1").is_some());
    assert!(cx.debug_bounds("device-ble-1").is_some());
    assert!(cx.debug_bounds("device-wifi-1").is_none());
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| {
            snapshot.devices.clear();
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("hub-computer").is_some());
    assert!(cx.debug_bounds("device-toolbar").is_none());
}

#[gpui::test]
fn actions_fit_both_rows_with_flow_notice_at_minimum_size(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| {
        let devices = (0..4)
            .map(|idx| DeviceInfo {
                id: format!("example-{idx}"),
                name: "超长示例设备名称".repeat(8),
                ..sample_device()
            })
            .collect::<Vec<_>>();
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: false,
            device_name: "示例电脑".repeat(12),
            devices: devices.into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    let hub = cx.debug_bounds("device-hub").unwrap();
    let host = cx.debug_bounds("hub-computer").unwrap();
    let images = [
        "device-image-0",
        "device-image-1",
        "device-image-2",
        "device-image-3",
    ]
    .map(|key| cx.debug_bounds(key).unwrap());
    for (idx, image) in images.iter().enumerate() {
        if idx > 0 {
            cx.simulate_click(image.center(), Default::default());
            cx.run_until_parked();
        }
        let toolbar = cx.debug_bounds("device-toolbar").unwrap();
        assert_eq!(image.center().x, toolbar.center().x);
        assert!(toolbar.right() < host.left() || host.right() < toolbar.left());
        assert!(toolbar.top() > image.bottom() && toolbar.bottom() <= hub.bottom());
        if let Some(lower) = images.get(idx + 2) {
            assert!(toolbar.bottom() < lower.top());
        }
    }
}

#[gpui::test]
fn mirror_audio_controls_stay_inside_their_rows_at_minimum_width(cx: &mut TestAppContext) {
    use crate::application_api::{MirrorSession, MirrorState, SessionId};
    let backend = TestBackend::new();
    let device = sample_device();
    let sessions = [0, 2].map(|screen_id| MirrorSession {
        id: SessionId(uuid::Uuid::new_v4()),
        device_id: device.id.clone(),
        screen_id,
        state: MirrorState::Streaming,
        audio_enabled: true,
    });
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            devices: vec![device.clone()].into(),
            mirror_sessions: sessions.into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail(device.id.clone()), cx);
    });
    cx.run_until_parked();
    let main = cx.debug_bounds("mirror-window-0").unwrap();
    let app = cx.debug_bounds("mirror-window-1").unwrap();
    assert!(main.bottom() <= app.top());
    for (selector, row) in [("mirror-audio-0", main), ("mirror-audio-1", app)] {
        let audio = cx.debug_bounds(selector).unwrap();
        assert!(audio.left() >= row.left() && audio.right() <= row.right());
        assert!(audio.top() >= row.top() && audio.bottom() <= row.bottom());
    }
}

fn device_page(backend: &TestBackend, cx: &mut Context<InterconnectView>) -> InterconnectView {
    let snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        devices: vec![sample_device()].into(),
        ..Default::default()
    };
    let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
    InterconnectView::new(services, cx)
}

#[gpui::test]
fn dragging_preserves_click_target_and_allows_reset(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    let mut events = cx.events::<PageEvent, _>(&page);
    let mut size = crate::gpui_app::workspace_window_sizes(true).0;
    size.width -= px(SIDEBAR_WIDTH_PX);
    cx.simulate_resize(size);
    cx.run_until_parked();
    let area = cx.debug_bounds("device-hub").unwrap();
    let start = cx.debug_bounds("device-image-0").unwrap().center();
    let target = point(area.right() - px(120.), area.bottom() - px(117.));
    let offset = point(px(8.), px(-6.));
    let left = MouseButton::Left;
    cx.simulate_mouse_down(start + offset, left, Default::default());
    cx.simulate_mouse_move(
        start + offset + point(px(12.), px(4.)),
        left,
        Default::default(),
    );
    cx.simulate_mouse_move(area.center() + offset, left, Default::default());
    cx.run_until_parked();
    assert_eq!(
        cx.debug_bounds("device-image-0").unwrap().center(),
        area.center()
    );
    assert!(cx.debug_bounds("device-toolbar").is_none());
    cx.simulate_mouse_move(target + offset, left, Default::default());
    cx.simulate_mouse_up(target + offset, left, Default::default());
    cx.run_until_parked();
    let moved = cx.debug_bounds("device-image-0").unwrap();
    assert_eq!(moved.center(), target);
    let bar = cx.debug_bounds("device-toolbar").unwrap();
    assert_eq!(moved.center().x, bar.center().x);
    assert!(bar.bottom() < moved.top() && bar.top() >= area.top());
    assert!(events.try_recv().is_err());
    cx.simulate_click(moved.center(), Default::default());
    assert!(cx.debug_bounds("device-toolbar").is_none());
    let reset = cx.debug_bounds("reset-device-layout").unwrap();
    cx.simulate_click(reset.center(), Default::default());
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-image-0").unwrap().center(), start);
    assert!(cx.debug_bounds("reset-device-layout").is_none());
}

#[gpui::test]
fn drop_avoids_other_devices_and_position_follows_device_id(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (root, cx) = cx.add_window_view(|_, cx| {
        let mut second = sample_device();
        second.id = "example-other".into();
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![sample_device(), second].into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    let (normal, minimum) = crate::gpui_app::workspace_window_sizes(true);
    cx.simulate_resize(normal);
    cx.run_until_parked();
    let original = cx.debug_bounds("device-image-0").unwrap();
    let other = cx.debug_bounds("device-image-1").unwrap();
    let left = MouseButton::Left;
    cx.simulate_mouse_down(original.center(), left, Default::default());
    cx.simulate_mouse_move(other.center(), left, Default::default());
    cx.simulate_mouse_up(other.center(), left, Default::default());
    cx.run_until_parked();
    let moved = cx.debug_bounds("device-image-0").unwrap();
    assert_ne!(moved, original);
    assert_eq!(cx.debug_bounds("device-image-1").unwrap(), other);
    let node = cx.debug_bounds("device-node-0").unwrap();
    assert!(!node.intersects(&cx.debug_bounds("device-node-1").unwrap()));
    assert!(!node.intersects(&cx.debug_bounds("hub-computer").unwrap()));
    root.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snapshot| snapshot.devices.swap(0, 1));
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-image-1").unwrap(), moved);
    cx.simulate_resize(minimum);
    cx.run_until_parked();
    let hub = cx.debug_bounds("device-hub").unwrap();
    let bar = cx.debug_bounds("device-toolbar").unwrap();
    assert!(bar.left() >= hub.left() && bar.right() <= hub.right());
    assert!(bar.top() >= hub.top() && bar.bottom() <= hub.bottom());
    cx.simulate_resize(normal);
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("device-image-1").unwrap(), moved);
}

#[gpui::test]
fn paging_targets_a_visible_device_and_wraps_back(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| {
        let devices = (0..5)
            .map(|idx| DeviceInfo {
                id: format!("example-{idx}"),
                ..sample_device()
            })
            .collect::<Vec<_>>();
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: devices.into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectView::new(services, cx)
    });
    let mut size = crate::gpui_app::workspace_window_sizes(true).1;
    size.width -= px(SIDEBAR_WIDTH_PX);
    cx.simulate_resize(size);
    cx.run_until_parked();
    let mut events = cx.events::<PageEvent, _>(&page);
    let first = cx.debug_bounds("device-node-0").unwrap();
    let third = cx.debug_bounds("device-node-2").unwrap();
    let hub = cx.debug_bounds("device-hub").unwrap();
    assert!(first.bottom() < third.top() && third.bottom() <= hub.bottom());
    assert!(cx.debug_bounds("device-node-4").is_none());
    cx.simulate_click(hub.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-toolbar").is_none());
    let image = cx.debug_bounds("device-image-2").unwrap();
    cx.simulate_click(image.center(), Default::default());
    cx.run_until_parked();
    assert!(events.try_recv().is_err());
    let toolbar = cx.debug_bounds("device-toolbar").unwrap();
    assert_eq!(toolbar.center().x, image.center().x);
    assert!(toolbar.top() > image.bottom() && toolbar.bottom() <= hub.bottom());
    assert_eq!(cx.debug_bounds("device-image-2").unwrap(), image);
    let details = cx.debug_bounds("device-name-2").unwrap();
    cx.simulate_click(details.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::OpenDeviceDetail(id)) if id == "example-2"
    ));
    let next = cx.debug_bounds("device-next").unwrap();
    cx.simulate_click(next.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-node-0").is_none());
    assert!(cx.debug_bounds("device-node-4").is_some());
    let send = cx.debug_bounds("device-send-4").unwrap();
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::SendFiles(Some(id))) if id == "example-4"
    ));
    let last = cx.debug_bounds("device-image-4").unwrap();
    cx.simulate_click(last.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-toolbar").is_none());
    assert_eq!(cx.debug_bounds("device-image-4").unwrap(), last);
    assert!(cx.debug_bounds("device-node-0").is_none());
    cx.simulate_click(next.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-actions-0").is_some());
}

#[gpui::test]
fn send_button_does_not_also_open_device_details(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    let mut events = cx.events::<PageEvent, _>(&page);
    let send = cx.debug_bounds("device-send-0").unwrap();
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::SendFiles(Some(id))) if id == "example-phone"
    ));
    assert!(events.try_recv().is_err());

    assert!(cx.debug_bounds("device-actions-0").is_some());
    let name = cx.debug_bounds("device-name-0").unwrap();
    cx.simulate_click(name.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::OpenDeviceDetail(id)) if id == "example-phone"
    ));
}

#[gpui::test]
fn device_types_gate_hub_toolbar_and_detail_actions(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let phone = sample_device();
    let pad = DeviceInfo::from_json(&serde_json::json!({
        "device_id": "example-pad",
        "device_name": "示例平板",
        "device_type": "xiaomi_pad",
        "connection_state": "connected",
        "sync_capable": true,
        "transport": "wlan",
    }));
    let pc = DeviceInfo::from_json(&serde_json::json!({
        "device_id": "example-pc",
        "device_name": "示例电脑",
        "device_type": "xiaomi_pc",
        "connection_state": "not_connected",
        "sync_capable": false,
    }));
    let tv = DeviceInfo::from_json(&serde_json::json!({
        "device_id": "example-tv",
        "device_name": "示例电视",
        "device_type": "xiaomi_tv",
        "connection_state": "not_connected",
        "sync_capable": false,
    }));
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![phone, pad, pc, tv].into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.run_until_parked();

    // 首页四台设备仅展示通道图标与简短连接状态，不重复展示类型短标签和屏幕状态文案；默认选中的手机展示投屏、传文件、响铃。
    for key in [
        "device-status-0",
        "device-status-1",
        "device-status-2",
        "device-status-3",
    ] {
        assert!(cx.debug_bounds(key).is_some());
    }
    for key in [
        "device-kind-0",
        "device-kind-1",
        "device-kind-2",
        "device-kind-3",
        "device-screen-0",
        "device-screen-1",
        "device-screen-2",
        "device-screen-3",
    ] {
        assert!(cx.debug_bounds(key).is_none());
    }
    assert!(cx.debug_bounds("device-wifi-0").is_some());
    assert!(cx.debug_bounds("device-ble-0").is_some());
    assert!(cx.debug_bounds("device-wifi-1").is_some());
    assert!(cx.debug_bounds("device-ble-1").is_none());
    for key in [
        "device-channel-2",
        "device-wifi-2",
        "device-ble-2",
        "device-channel-3",
        "device-wifi-3",
        "device-ble-3",
    ] {
        assert!(cx.debug_bounds(key).is_none());
    }
    assert!(cx.debug_bounds("device-mirror-0").is_some());
    assert!(cx.debug_bounds("device-send-0").is_some());
    assert!(cx.debug_bounds("device-ring-0").is_some());
    assert!(cx.debug_bounds("device-unlock-0").is_some());

    // 选中 PC：保留传文件与响铃，不展示投屏。
    let pc_img = cx.debug_bounds("device-image-2").unwrap();
    cx.simulate_click(pc_img.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-toolbar").is_some());
    assert!(cx.debug_bounds("device-mirror-2").is_none());
    assert!(cx.debug_bounds("device-ring-2").is_some());
    assert!(cx.debug_bounds("device-send-2").is_some());
    assert!(cx.debug_bounds("device-unlock-2").is_none());

    // 选中电视：无可用快捷操作，不渲染空白工具条。
    let tv_img = cx.debug_bounds("device-image-3").unwrap();
    cx.simulate_click(tv_img.center(), Default::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-toolbar").is_none());

    // 手机详情：完整能力与最近应用均展示。
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-hotspot-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-send-file-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-remote-files-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-ring-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_some());

    // 平板详情：不展示手机热点，其余投屏/文件/响铃/最近应用均保留。
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-pad".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-hotspot-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-send-file-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-remote-files-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-ring-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_some());

    // PC 详情：保留传文件与响铃，隐藏投屏、热点、远程文件与最近应用。
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-pc".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-hotspot-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-remote-files-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-ring-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_none());
    assert!(cx.debug_bounds("dev-detail-send-file-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_none());

    // 电视详情：无不支持的操作按钮与最近应用。
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-tv".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-send-file-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_none());
}

#[gpui::test]
fn xiaomi_pad_keeps_mirror_but_hides_phone_unlock_actions(cx: &mut TestAppContext) {
    use crate::application_api::DeviceMode;

    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let mut snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![sample_device()].into(),
            ..Default::default()
        };
        snapshot.device_profile.mode = DeviceMode::XiaomiPad;
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-mirror-0").is_some());
    assert!(cx.debug_bounds("device-unlock-0").is_none());

    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_none());
}

#[gpui::test]
fn other_pc_keeps_file_actions_and_hides_unavailable_services(cx: &mut TestAppContext) {
    use crate::application_api::{Business, DeviceMode, IdentityPlan};

    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let mut snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![sample_device()].into(),
            ..Default::default()
        };
        snapshot.device_profile.mode = DeviceMode::OtherPc;
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-send-0").is_some());
    assert!(cx.debug_bounds("device-ring-0").is_none());
    assert!(cx.debug_bounds("device-mirror-0").is_none());
    assert!(cx.debug_bounds("device-unlock-0").is_none());
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-send-file-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-remote-files-btn").is_some());
    assert!(cx.debug_bounds("dev-detail-mirror-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-hotspot-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-ring-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-unlock-btn").is_none());
    assert!(cx.debug_bounds("dev-detail-recent-apps").is_none());

    for ready in [true, false] {
        workspace.update(cx, |root, cx| {
            root.update_snapshot(Domain::Settings, cx, |snapshot| {
                let profile = &mut snapshot.device_profile;
                profile.custom_identities = true;
                profile.secondary_ready = ready;
                profile.identity_plan = IdentityPlan::pair(DeviceMode::OtherPc, DeviceMode::XiaomiPc);
                profile.identity_plan.assign(Business::RemoteFile, DeviceMode::XiaomiPc);
            });
        });
        cx.run_until_parked();
        for id in [
            "dev-detail-remote-files-btn", "dev-detail-mirror-btn",
            "dev-detail-hotspot-btn", "dev-detail-ring-btn",
        ] {
            assert_eq!(cx.debug_bounds(id).is_some(), ready, "{id}");
        }
        assert!(cx.debug_bounds("dev-detail-send-file-btn").is_some());
    }
}

#[gpui::test]
fn device_detail_hotspot_card_recovers_from_failure_and_shows_wifi_retry(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let phone = sample_device();
    let snapshot = AppSnapshot {
        logged_in: true,
        cross_device_flow_enabled: true,
        devices: vec![phone].into(),
        hotspot_devices: vec![HotspotDeviceView {
            device_id: "example-phone".into(),
            phase: "Opening".into(),
            transport: Some("wlan".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    let (initial, _) = crate::gpui_app::workspace_window_sizes(true);
    cx.simulate_resize(initial);
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-hotspot-card").is_some());
    assert!(cx.debug_bounds("hotspot-retry-btn").is_none());

    // 后端路由失败后，界面应展示失败卡片与重试按钮，不得停留在开启中。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Hotspot, cx, |snapshot| {
            snapshot.hotspot_devices = vec![HotspotDeviceView {
                device_id: "example-phone".into(),
                phase: "Failed".into(),
                route_status: Some(15021),
                error_message: Some("手机拒绝热点逻辑通道（status=15021）".into()),
                ..Default::default()
            }];
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-hotspot-card").is_some());
    assert!(cx.debug_bounds("hotspot-retry-btn").is_some());

    // 开启成功但自动连接 Wi-Fi 失败时，应展示重连 Wi-Fi 与复制密码按钮。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Hotspot, cx, |snapshot| {
            snapshot.hotspot_devices = vec![HotspotDeviceView {
                device_id: "example-phone".into(),
                phase: "Active".into(),
                ssid: "ExamplePhoneAP".into(),
                password: "fixture-password".into(),
                wifi_state: "Failed".into(),
                wifi_error: Some("未扫描到热点 Wi-Fi".into()),
                ..Default::default()
            }];
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("hotspot-connect-wifi-btn").is_some());
    assert!(cx.debug_bounds("hotspot-copy-pwd-btn").is_some());
    assert!(cx.debug_bounds("hotspot-retry-btn").is_none());

    // 关闭复位为 Idle 后，热点卡片应彻底隐藏。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Hotspot, cx, |snapshot| {
            snapshot.hotspot_devices = vec![HotspotDeviceView {
                device_id: "example-phone".into(),
                phase: "Idle".into(),
                ..Default::default()
            }];
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("dev-detail-hotspot-card").is_none());
}

#[gpui::test]
fn interconnect_hub_artwork_renders_synchronously_without_async_resource_loader(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (_, cx) = cx.add_window_view(|_, cx| device_page(&backend, cx));
    cx.update(|_, app| {
        for path in [
            "sidebar/interconnect_sky.svg",
            "sidebar/interconnect_computer.svg",
            "sidebar/device_phone.svg",
        ] {
            let resource = gpui::Resource::Embedded(path.into());
            assert!(
                !app.has_asset::<gpui::ImgResourceLoader>(&resource),
                "首屏静态插图 {path} 不应再经异步 ImgResourceLoader 加载"
            );
        }
    });
}

#[gpui::test]
fn focus_search_stays_in_place_on_device_hub_and_device_detail(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    cx.update(bind_workspace_keys);
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![sample_device()].into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.update(|window, app| {
        window.activate_window();
        let focus = workspace.read(app).focus_handle.clone();
        window.focus(&focus, app);
    });
    cx.run_until_parked();

    // 在设备互联首页触发 ⌘F：原地不动，不跳转到剪贴板。
    cx.dispatch_action(shortcuts::FocusSearch);
    cx.run_until_parked();
    workspace.read_with(cx, |root, _| {
        assert_eq!(root.route.nav, SidebarNavItem::FindDevice);
        assert_eq!(root.route.detail, None);
    });

    // 进入设备详情页后触发 ⌘F：不退出详情，也不跳转到剪贴板。
    workspace.update(cx, |root, cx| {
        root.on_page_event(PageEvent::OpenDeviceDetail("example-phone".into()), cx);
    });
    cx.run_until_parked();
    cx.dispatch_action(shortcuts::FocusSearch);
    cx.run_until_parked();
    workspace.read_with(cx, |root, _| {
        assert_eq!(root.route.nav, SidebarNavItem::FindDevice);
        assert_eq!(root.route.detail, Some(InlineSubpage::DeviceDetail));
    });
    assert!(cx.debug_bounds("dev-detail-toggle-info").is_some());
}

/// 收集辅助功能树中未被 `workspace-base-inert` 隔离容器遮蔽的可见节点（返回 element_id 与 aria.role）。
fn collect_visible_a11y_nodes(tree: &serde_json::Value) -> Vec<(Option<String>, Option<String>)> {
    let Some(root_key) = tree.get("root").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let Some(nodes) = tree.get("nodes").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut visible = Vec::new();
    let mut stack = vec![root_key];
    while let Some(key) = stack.pop() {
        let Some(node) = nodes.get(key) else {
            continue;
        };
        let element_id = node
            .get("element_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        if element_id
            .as_deref()
            .is_some_and(|id| id.contains("workspace-base-inert"))
        {
            continue;
        }
        let role = node
            .get("aria")
            .and_then(|aria| aria.get("role"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        visible.push((element_id, role));
        if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
            for child in children {
                if let Some(child_key) = child.as_str() {
                    stack.push(child_key);
                }
            }
        }
    }
    visible
}

#[gpui::test]
fn opening_diagnostics_modal_hides_background_a11y_tree_and_exposes_modal_controls(
    cx: &mut TestAppContext,
) {
    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: vec![sample_device()].into(),
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).0);
    cx.simulate_accessibility_activation();
    cx.refresh().unwrap();
    cx.run_until_parked();

    let baseline_json = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .expect("开启辅助功能后应输出 A11y 树 JSON");
    let baseline: serde_json::Value = serde_json::from_str(&baseline_json).unwrap();
    let baseline_has_inert = baseline
        .get("nodes")
        .and_then(|v| v.as_object())
        .is_some_and(|nodes| {
            nodes.values().any(|node| {
                node.get("element_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.contains("workspace-base-inert"))
            })
        });
    assert!(
        !baseline_has_inert,
        "无模态弹窗时不应挂载 workspace-base-inert 隔离节点"
    );
    let baseline_visible = collect_visible_a11y_nodes(&baseline);
    assert!(
        baseline_visible
            .iter()
            .any(|(id, _)| id.as_deref().is_some_and(|id| id.contains("sb-interconnect"))),
        "无模态弹窗时侧栏导航应暴露在可见辅助功能树中"
    );
    assert!(
        baseline_visible
            .iter()
            .any(|(id, _)| id.as_deref().is_some_and(|id| id.contains("sb-cloud-todos"))),
        "侧栏显式「待办」入口应暴露在可见辅助功能树中"
    );

    workspace.update(cx, |root, cx| {
        root.open_control_modal(ControlTab::Diagnostics, cx);
    });
    cx.refresh().unwrap();
    cx.run_until_parked();

    let modal_json = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .expect("打开诊断弹窗后应输出 A11y 树 JSON");
    let modal_tree: serde_json::Value = serde_json::from_str(&modal_json).unwrap();
    let has_inert_container = modal_tree
        .get("nodes")
        .and_then(|v| v.as_object())
        .is_some_and(|nodes| {
            nodes.values().any(|node| {
                node.get("element_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id.contains("workspace-base-inert"))
                    && node
                        .get("aria")
                        .and_then(|aria| aria.get("role"))
                        .and_then(|v| v.as_str())
                        == Some("GenericContainer")
            })
        });
    assert!(
        has_inert_container,
        "打开弹窗时底层主工作区必须由 workspace-base-inert 隔离容器包裹"
    );

    let modal_visible = collect_visible_a11y_nodes(&modal_tree);
    for hidden_id in [
        "sb-interconnect",
        "sb-clipboard",
        "sb-cloud-todos",
        "sidebar-account-footer",
    ] {
        assert!(
            !modal_visible
                .iter()
                .any(|(id, _)| id.as_deref().is_some_and(|id| id.contains(hidden_id))),
            "弹窗打开后底层元素 {hidden_id} 不应继续暴露在可见辅助功能树中"
        );
    }
    assert!(
        modal_visible
            .iter()
            .any(|(_, role)| role.as_deref() == Some("Dialog")),
        "诊断弹窗应以 Dialog 角色暴露在可见辅助功能树中"
    );
    assert!(
        modal_visible
            .iter()
            .any(|(_, role)| role.as_deref() == Some("Button")),
        "诊断弹窗内的可交互按钮仍应暴露在可见辅助功能树中"
    );
}

#[gpui::test]
fn empty_discovery_state_renders_actionable_buttons_across_four_states(cx: &mut TestAppContext) {
    use crate::application_api::{BleView, DeviceMode, DeviceProfileState};

    let backend = TestBackend::new();
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let mut snapshot = AppSnapshot {
            logged_in: true,
            cross_device_flow_enabled: true,
            devices: Vec::new().into(),
            ..Default::default()
        };
        snapshot.ble = BleView {
            radio_on: Some(false),
            ..Default::default()
        };
        snapshot.device_profile = DeviceProfileState {
            mode: DeviceMode::XiaomiPc,
            identity_ready: true,
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectWorkspace::with_services(services, cx)
    });
    cx.simulate_resize(crate::gpui_app::workspace_window_sizes(true).1);
    cx.run_until_parked();

    // 1. 小米电脑身份蓝牙关闭时展示「连接诊断」。
    assert!(cx.debug_bounds("find-dev-empty-diag-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_none());
    assert!(cx.debug_bounds("find-dev-empty-cert-btn").is_none());

    // 仅局域网的其他电脑身份不受蓝牙状态限制，缺少证书时仍应提供配置入口。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snap| {
            snap.device_profile.mode = DeviceMode::OtherPc;
            snap.device_profile.identity_ready = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-dev-empty-cert-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_none());

    // 1b. 蓝牙关闭但同时满足 MacBook 扫码条件：并列展示「扫码添加设备」与「连接诊断」。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snap| {
            snap.device_profile.mode = DeviceMode::MacBook;
            snap.device_profile.identity_ready = true;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-diag-btn").is_some());

    // 2. 证书未就绪：展示「前往处理证书」与「连接诊断」。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Device, cx, |snap| {
            snap.ble.radio_on = Some(true);
        });
        root.update_snapshot(Domain::Settings, cx, |snap| {
            snap.device_profile.identity_ready = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-dev-empty-cert-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-diag-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_none());

    // 3. MacBook 扫码就绪：展示「扫码添加设备」与「连接诊断」。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snap| {
            snap.device_profile.mode = DeviceMode::MacBook;
            snap.device_profile.identity_ready = true;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-diag-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-cert-btn").is_none());

    // 4. 无法确定原因（非 MacBook 且蓝牙/证书均正常）：展示「连接诊断」。
    workspace.update(cx, |root, cx| {
        root.update_snapshot(Domain::Settings, cx, |snap| {
            snap.device_profile.mode = DeviceMode::XiaomiPc;
            snap.device_profile.identity_ready = true;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("find-dev-empty-diag-btn").is_some());
    assert!(cx.debug_bounds("find-dev-empty-qr-btn").is_none());
    assert!(cx.debug_bounds("find-dev-empty-cert-btn").is_none());
}
