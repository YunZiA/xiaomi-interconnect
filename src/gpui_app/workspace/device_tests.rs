//! 通过 GPUI 实际布局和事件冒泡检查首页，不启动设备发现或系统文件选择器。

use super::*;
use crate::continuity::netbus::options::screen_state;
use crate::gpui_app::backend::{AppSnapshot, SyncDeviceView};
use crate::gpui_app::components::SIDEBAR_WIDTH_PX;
use crate::gpui_app::store::test_support::TestBackend;
use gpui::{px, TestAppContext};

fn sample_device() -> SyncDeviceView {
    SyncDeviceView::from_json(&serde_json::json!({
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
fn device_status_stays_beside_name_at_default_and_minimum_sizes(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let mut tablet = sample_device();
    tablet.id = "example-tablet".into();
    tablet.device_type = "tablet".into();
    tablet.name = "用于测试截断的超长示例平板名称".repeat(5);
    tablet.screen_state = Some(screen_state::OFF);
    let snapshot = AppSnapshot {
        logged_in: true,
        mirror_devices: vec![tablet.id.clone()],
        devices: vec![sample_device(), tablet],
        ..Default::default()
    };
    let (workspace, cx) = cx.add_window_view(|_, cx| {
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        services.runtime.update(cx, |store, cx| {
            store.set_hotspot_target(Some("example-tablet".into()), cx);
        });
        InterconnectWorkspace::with_services(services, cx)
    });
    let (initial, minimum) = crate::gpui_app::workspace_window_sizes(true);
    for size in [initial, minimum] {
        cx.simulate_resize(size);
        cx.run_until_parked();
        let sidebar = cx.debug_bounds("workspace-sidebar").unwrap();
        let card = cx.debug_bounds("device-card-0").unwrap();
        let name = cx.debug_bounds("device-name-0").unwrap();
        let screen = cx.debug_bounds("device-screen-0").unwrap();
        assert_eq!(sidebar.size.width, px(SIDEBAR_WIDTH_PX));
        assert_eq!(card.size.height, px(96.0));
        assert!(card.left() > sidebar.right() && card.right() <= size.width);
        assert!(screen.left() >= name.right() && screen.left() - name.right() <= px(13.0));
        let long_name = cx.debug_bounds("device-name-1").unwrap();
        let off = cx.debug_bounds("device-screen-1").unwrap();
        let actions = cx.debug_bounds("device-actions-1").unwrap();
        assert!(long_name.size.width > px(0.0) && long_name.right() <= off.left());
        assert!(off.right() < actions.left() && actions.right() <= card.right());
        assert!(cx.debug_bounds("sidebar-account-footer").unwrap().bottom() <= size.height);
    }

    workspace.update(cx, |root, cx| {
        root.update_snapshot(cx, |snapshot| {
            snapshot.devices[0].screen_state = None;
            snapshot.devices[1].sync_capable = false;
        });
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("device-screen-0").is_none());
    assert!(cx.debug_bounds("device-screen-1").is_none());
    assert!(cx.debug_bounds("device-card-1").is_some());
}

#[gpui::test]
fn send_button_does_not_also_open_device_details(cx: &mut TestAppContext) {
    let backend = TestBackend::new();
    let (page, cx) = cx.add_window_view(|_, cx| {
        let snapshot = AppSnapshot {
            logged_in: true,
            devices: vec![sample_device()],
            ..Default::default()
        };
        let services = ViewServices::with_snapshot(backend.client.clone(), snapshot, cx);
        InterconnectView::new(services, cx)
    });
    let mut events = cx.events::<PageEvent, _>(&page);
    let send = cx.debug_bounds("device-send-0").unwrap();
    cx.simulate_click(send.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::SendFiles(Some(id))) if id == "example-phone"
    ));
    assert!(events.try_recv().is_err());

    let name = cx.debug_bounds("device-name-0").unwrap();
    cx.simulate_click(name.center(), Default::default());
    cx.run_until_parked();
    assert!(matches!(
        events.try_recv(),
        Ok(PageEvent::OpenDeviceDetail(id)) if id == "example-phone"
    ));
}
